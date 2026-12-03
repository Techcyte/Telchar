//! Runs one authenticated Nix worker session from operation dispatch through durable build completion and cleanup.

use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use nix_worker_protocol::{
    ProtocolSessionLimits, WorkerInput, WorkerOperation, WorkerReader, WorkerTrust,
    write_query_valid_paths_response,
};

use crate::backend::{BuildBackend, BuildStatus};
use crate::build::BuildRequest;
use crate::store::query::QueryValidPathsStore;

static BUILD_REQUEST_SEQUENCE: AtomicU64 = AtomicU64::new(0);
static DERIVATION_LEASE_SEQUENCE: AtomicU64 = AtomicU64::new(0);
static OUTPUT_LEASE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

mod builder;
mod graph;
mod input;
mod logs;
mod node;
mod output;
mod parallel;

pub use builder::SessionBuilder;
use builder::SessionContext;
use input::{SessionInput, requester_disconnected};

fn run_worker_session(context: SessionContext<'_>) -> io::Result<()> {
    let SessionContext {
        input,
        output,
        limits,
        backend_targets,
        running_disconnect_policy,
        output_retention,
        publication_policy,
        retain_original_derivations,
        output_substitution,
        output_hook,
        maximum_retained_input_bytes,
        stored_build_limits,
        direct_store_keep_going,
        direct_store_continue_after_failure,
        store_query,
        build_executor,
        store_export,
        store_import,
        store_closure,
        store_retention,
        store_substitution,
        database,
        session_id,
        audit_subject,
        quota_subject,
        audit,
        transfer_limits,
        object_admission,
        rate_admission,
        disk_reserve,
        disk_probe,
        shared_builds,
        shared_build_scheduler,
        scheduling_limits,
        direct_store_speculative_dependents,
        direct_store_max_concurrent_nodes,
        node_resources,
    } = context;
    let _session = tracing::debug_span!("worker.session", session_id).entered();
    let mut output = output::SessionOutput::new(output);
    let store_directory = crate::service::disk_reserve::gateway_store_directory()?;
    let mut inbound_budget = crate::service::transfer_limits::TransferBudget::new(
        transfer_limits.maximum_inbound_session_bytes,
    );
    let mut outbound_budget = crate::service::transfer_limits::TransferBudget::new(
        transfer_limits.maximum_outbound_session_bytes,
    );
    let mut object_counts = crate::service::transfer_limits::ObjectSessionCounts::default();
    let mut cancellation_input = input.try_clone()?;
    let input = SessionInput::new(input, limits.incomplete_message_idle_timeout);
    let mut reader = WorkerReader::new(input, limits);
    let handshake = tracing::trace_span!("worker.handshake").entered();
    let negotiated = reader.perform_server_handshake(&mut output, &[])?;
    reader.complete_server_post_handshake(
        &mut output,
        negotiated.version,
        "telchar",
        WorkerTrust::Trusted,
    )?;
    drop(handshake);
    if let Some(audit) = audit {
        audit.started(negotiated.version);
    }

    // The session alone frames responses and applies requester disconnect policy.
    macro_rules! respond_to_admitted_node {
        ($admitted:expr, $request_started:expr, $build_mode:expr, $requested_system:expr, $build_audit:expr, $failure_target:expr, $structured_failure:expr, $collect:expr, $detached:expr, $write_success:expr $(,)?) => {{
            let mut admitted = $admitted;
            let request_started = $request_started;
            let build_audit = $build_audit;
            let requester_detached = std::sync::atomic::AtomicBool::new($detached.get());
            let outcome = node::execute_admitted_node(
                node::NodeContext {
                    speculative: None,
                    store_query, build_executor, store_export, store_closure, store_retention,
                    store_substitution, database, session_id, audit_subject, quota_subject,
                    output_retention, publication_policy, retain_original_derivations, original_derivation: None, output_substitution, output_hook, maximum_retained_input_bytes, disk_reserve, disk_probe,
                    store_directory: &store_directory, shared_builds, shared_build_scheduler,
                    request_backend_counts: std::collections::BTreeMap::new(),
                    preparation: None,
                    scheduling_limits, build_mode: $build_mode, requested_system: $requested_system,
                    request_started: (!$collect).then_some(request_started),
                },
                &mut admitted,
                node::NodeIo {
                    log: &mut |event| {
                        if requester_detached.load(Ordering::Relaxed) { return Ok(()); }
                        match event {
                            node::NodeLog::Following => {
                                nix_worker_protocol::write_stderr_frame(
                                    &mut output,
                                    nix_worker_protocol::StderrFrame::Next {
                                        message: b"identical build already in progress\n".to_vec(),
                                    },
                                )?;
                                output.flush()
                            }
                            node::NodeLog::Chunk(chunk) => match output.log(chunk) {
                                Ok(()) => Ok(()),
                                Err(error) if running_disconnect_policy == crate::service::deployment::RunningDisconnectPolicy::DetachAndFinish => {
                                    requester_detached.store(true, Ordering::Relaxed);
                                    tracing::info!(
                                        event = "worker.build_derivation.requester_detached",
                                        phase = "response-write", error_kind = ?error.kind(),
                                        running_disconnect_policy = running_disconnect_policy.as_str(),
                                        "running build detached from requester"
                                    );
                                    Ok(())
                                }
                                Err(error) => Err(error),
                            },
                        }
                    },
                    cancelled: &mut || {
                        let disconnected = requester_disconnected(&mut cancellation_input)?;
                        if disconnected && running_disconnect_policy == crate::service::deployment::RunningDisconnectPolicy::DetachAndFinish {
                            if !requester_detached.swap(true, Ordering::Relaxed) {
                                tracing::info!(
                                    event = "worker.build_derivation.requester_detached",
                                    phase = "request-read",
                                    running_disconnect_policy = running_disconnect_policy.as_str(),
                                    "running build detached from requester"
                                );
                            }
                            return Ok(false);
                        }
                        Ok(disconnected)
                    },
                    detached: &|| requester_detached.load(Ordering::Relaxed),
                },
            );
            $detached.set($detached.get() || requester_detached.load(Ordering::Relaxed));
            match outcome {
                node::NodeOutcome::Succeeded { cached, audit_status } => {
                    if let Some(build_audit) = build_audit.as_ref() {
                        build_audit.completed(audit_status, admitted.expected_outputs().iter()
                            .map(|(_, path)| String::from_utf8_lossy(path).into_owned()).collect());
                    }
                    tracing::debug!(event = "worker.response.boundary", session_id, derivation_path = %String::from_utf8_lossy(admitted.derivation_path()), channel = "build-result", phase = "start", outcome = "succeeded", cached, detached = requester_detached.load(Ordering::Relaxed));
                    if !requester_detached.load(Ordering::Relaxed) {
                        let response = crate::service::activity::run("respond", || $write_success(&mut output, negotiated.version, cached, &admitted));
                        tracing::debug!(event = "worker.response.boundary", session_id, derivation_path = %String::from_utf8_lossy(admitted.derivation_path()), channel = "build-result", phase = "complete", success = response.is_ok(), error_kind = ?response.as_ref().err().map(io::Error::kind));
                        response?;
                    }
                    if !$collect { crate::service::metrics::build_request_finished(request_started.elapsed(), "succeeded", None); }
                    Ok(())
                }
                node::NodeOutcome::Failed(failure) => {
                    tracing::debug!(event = "worker.response.boundary", session_id, derivation_path = %String::from_utf8_lossy(admitted.derivation_path()), channel = "build-result", phase = "start", outcome = "build-failed", status = failure.status, detached = requester_detached.load(Ordering::Relaxed));
                    if let Some(build_audit) = build_audit.as_ref() { build_audit.completed("failed", Vec::new()); }
                    if !$collect && !requester_detached.load(Ordering::Relaxed) {
                        let response = if $structured_failure {
                            nix_worker_protocol::write_build_failure_response(
                                &mut output, negotiated.version, $failure_target, failure.status, &failure.message,
                            )
                        } else {
                            nix_worker_protocol::write_worker_error(&mut output, &failure.message).and_then(|()| output.flush())
                        };
                        tracing::debug!(event = "worker.response.boundary", session_id, derivation_path = %String::from_utf8_lossy(admitted.derivation_path()), channel = "build-result", phase = "complete", success = response.is_ok(), error_kind = ?response.as_ref().err().map(io::Error::kind));
                        response?;
                    }
                    if !$collect { crate::service::metrics::build_request_finished(request_started.elapsed(), "failed", Some("nix-build")); }
                    Err(failure)
                }
                node::NodeOutcome::SessionFatal(error) => match error {
                    node::NodeSessionFatal::Reject { rejection, message } => return reject(&mut output, rejection, &message),
                    node::NodeSessionFatal::Io(error) => {
                        tracing::debug!(event = "worker.response.boundary", session_id, derivation_path = %String::from_utf8_lossy(admitted.derivation_path()), channel = "gateway-error", outcome = "io-failed", error_kind = ?error.kind());
                        return Err(error);
                    },
                    node::NodeSessionFatal::Detached => {
                        tracing::debug!(event = "worker.response.boundary", session_id, derivation_path = %String::from_utf8_lossy(admitted.derivation_path()), channel = "build-result", outcome = "detached");
                        return Ok(());
                    },
                },
            }
        }};
    }

    'operations: loop {
        let receiving = tracing::enabled!(tracing::Level::TRACE).then(std::time::Instant::now);
        let operation = reader.read_operation();
        tracing::trace!(event = "worker.operation.received", operation = ?operation.as_ref().ok(), elapsed_us = receiving.map(|start| start.elapsed().as_micros() as u64), success = operation.is_ok());
        let _operation =
            tracing::info_span!("worker.operation", operation = ?operation.as_ref().ok()).entered();
        tracing::debug!(event = "worker.operation.boundary", phase = "received", operation = ?operation.as_ref().ok(), error_kind = ?operation.as_ref().err().map(io::Error::kind));
        match operation {
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
                tracing::info!(
                    event = "worker.session.closed",
                    reason = "peer-eof",
                    phase = "read-operation",
                    "worker protocol peer ended input"
                );
                return Ok(());
            }
            Err(error) if error.kind() == io::ErrorKind::TimedOut => {
                tracing::error!(
                    event = "worker.session.timed_out",
                    "worker protocol session timed out"
                );
                return Ok(());
            }
            Err(_) => {
                return reject(&mut output, "unknown-operation", "unknown worker operation");
            }
            Ok(WorkerOperation::BuildDerivation) => {
                let request_started = std::time::Instant::now();
                let request = match crate::service::activity::run("decode-build", || {
                    reader.complete_build_derivation()
                }) {
                    Ok(request) => request,
                    Err(error) if error.kind() == io::ErrorKind::TimedOut => {
                        tracing::error!(
                            event = "worker.session.timed_out",
                            "worker protocol session timed out"
                        );
                        return Ok(());
                    }
                    Err(error) if error.kind() == io::ErrorKind::InvalidInput => {
                        tracing::warn!(
                            event = "worker.build_derivation.rejected",
                            phase = "decode",
                            diagnostic = %error,
                            "BuildDerivation request rejected"
                        );
                        return reject(
                            &mut output,
                            "invalid-build-derivation",
                            "invalid BuildDerivation request",
                        );
                    }
                    Err(error) => {
                        tracing::warn!(
                            event = "worker.build_derivation.rejected",
                            phase = "decode",
                            diagnostic = %error,
                            "BuildDerivation request rejected"
                        );
                        return reject(
                            &mut output,
                            "invalid-build-derivation",
                            "invalid BuildDerivation request",
                        );
                    }
                };
                let build_audit = audit.map(|audit| {
                    let outputs = request
                        .outputs()
                        .iter()
                        .map(|output| String::from_utf8_lossy(output.name()).into_owned())
                        .collect::<Vec<_>>()
                        .join(",");
                    audit.build(vec![format!(
                        "{}!{outputs}",
                        String::from_utf8_lossy(request.drv_path())
                    )])
                });
                let build_span = tracing::info_span!(
                    "worker.build",
                    derivation_path = %String::from_utf8_lossy(request.drv_path()),
                );
                let _build_span = build_span.enter();
                tracing::info!(
                    event = "worker.build.requested",
                    derivation_path = %String::from_utf8_lossy(request.drv_path()),
                    "worker derivation build requested"
                );
                let admitted = match crate::service::activity::run("admission", || {
                    BuildRequest::from_worker_request(&request, backend_targets)
                }) {
                    Ok(admitted) => admitted,
                    Err(error) if error.kind() == io::ErrorKind::InvalidInput => {
                        tracing::warn!(
                            event = "worker.build_derivation.rejected",
                            phase = "admission",
                            diagnostic = %error,
                            "BuildDerivation request rejected"
                        );
                        return reject(
                            &mut output,
                            "unsupported-build-derivation",
                            "unsupported BuildDerivation request",
                        );
                    }
                    Err(error) => {
                        tracing::warn!(
                            event = "worker.build_derivation.rejected",
                            phase = "admission",
                            diagnostic = %error,
                            "BuildDerivation request rejected"
                        );
                        return reject(
                            &mut output,
                            "invalid-build-derivation",
                            "invalid BuildDerivation request",
                        );
                    }
                };
                let request_detached = std::cell::Cell::new(false);
                let _ = respond_to_admitted_node!(
                    admitted,
                    request_started,
                    request.build_mode(),
                    request.platform(),
                    build_audit,
                    None,
                    true,
                    false,
                    request_detached,
                    |output, version, already_valid, build: &BuildRequest| {
                        nix_worker_protocol::write_build_derivation_success_response(
                            output,
                            version,
                            already_valid,
                            &build.output_realizations()?,
                        )
                    },
                );
            }
            Ok(
                operation @ (WorkerOperation::BuildPaths | WorkerOperation::BuildPathsWithResults),
            ) => {
                let with_results = operation == WorkerOperation::BuildPathsWithResults;
                let operation_name = if with_results {
                    "BuildPathsWithResults"
                } else {
                    "BuildPaths"
                };
                let request_started = std::time::Instant::now();
                let request = match crate::service::activity::run("decode-build", || {
                    reader.complete_build_paths_with_results()
                }) {
                    Ok(request) if request.build_mode() == 0 && !request.targets().is_empty() => {
                        request
                    }
                    Ok(_) => {
                        let message = format!("unsupported {operation_name} request");
                        return reject(
                            &mut output,
                            "unsupported-build-paths-with-results",
                            &message,
                        );
                    }
                    Err(_) => {
                        return reject(
                            &mut output,
                            "invalid-build-paths-with-results",
                            "invalid BuildPathsWithResults request",
                        );
                    }
                };
                let build_audit = audit.map(|audit| {
                    audit.build(
                        request
                            .targets()
                            .iter()
                            .map(|target| String::from_utf8_lossy(target).into_owned())
                            .collect(),
                    )
                });
                let direct_store_request_id = build_request_id();
                let multiple = request.targets().len() > 1;
                let keep_going = reader.keep_going().unwrap_or(direct_store_keep_going);
                let continue_after_failure = direct_store_continue_after_failure
                    && running_disconnect_policy
                        == crate::service::deployment::RunningDisconnectPolicy::DetachAndFinish;
                let mut completed_outputs = std::collections::BTreeSet::new();

                let needs_roots = multiple
                    || request.targets()[0].ends_with(b".drv")
                    || request.targets()[0].contains(&b'!');
                let mut graph_roots = match needs_roots
                    .then(|| store_export.temporary_roots())
                    .transpose()
                {
                    Ok(roots) => roots,
                    Err(_) => {
                        return reject(
                            &mut output,
                            "gateway-store-retention",
                            "gateway store retention failed",
                        );
                    }
                };
                let mut outcomes = std::collections::BTreeMap::<Vec<u8>, (u64, String)>::new();
                let mut derivation_paths = Vec::new();
                for target in request.targets() {
                    if !target.ends_with(b".drv") && !target.contains(&b'!') {
                        if multiple && graph_roots.as_mut().unwrap().retain(target).is_err() {
                            return reject(
                                &mut output,
                                "gateway-store-retention",
                                "gateway store retention failed",
                            );
                        }
                        let valid_paths = match store_query
                            .query_valid_paths([target.clone()].as_slice(), false)
                        {
                            Ok(paths) => paths,
                            Err(error) => {
                                tracing::error!(
                                    event = "worker.build_paths_with_results.validity_failed",
                                    reason = error.to_string(),
                                    "BuildPathsWithResults target validity query failed"
                                );
                                return reject(
                                    &mut output,
                                    "build-paths-with-results-validity",
                                    "BuildPathsWithResults target validity query failed",
                                );
                            }
                        };
                        if valid_paths == [target.clone()] {
                            if multiple {
                                completed_outputs
                                    .insert(String::from_utf8_lossy(target).into_owned());
                                outcomes.insert(target.clone(), (2, String::new()));
                                continue;
                            }
                            if let Some(build_audit) = build_audit.as_ref() {
                                build_audit.completed(
                                    "already-valid",
                                    vec![String::from_utf8_lossy(target).into_owned()],
                                );
                            }
                            if with_results {
                                nix_worker_protocol::write_build_paths_with_results_success_response(
                                &mut output,
                                negotiated.version,
                                [(target.as_slice(), true)],
                            )?;
                            } else {
                                output
                                    .write_all(&nix_worker_protocol::STDERR_LAST.to_le_bytes())?;
                                output.write_all(&1_u64.to_le_bytes())?;
                                output.flush()?;
                            }
                            crate::service::metrics::build_request_finished(
                                request_started.elapsed(),
                                "succeeded",
                                None,
                            );
                            tracing::info!(
                                event = "worker.build_paths_with_results.completed",
                                status = "already-valid",
                                "BuildPathsWithResults request completed"
                            );
                            continue 'operations;
                        }
                        return reject(
                            &mut output,
                            "invalid-build-paths-with-results",
                            "invalid BuildPathsWithResults request",
                        );
                    }
                    let derivation_path = target
                        .split(|byte| *byte == b'!')
                        .next()
                        .unwrap_or(target.as_slice());
                    let derivation_path = match std::str::from_utf8(derivation_path) {
                        Ok(path) => std::path::Path::new(path),
                        Err(_) => {
                            return reject(
                                &mut output,
                                "invalid-build-paths-with-results",
                                "invalid BuildPathsWithResults request",
                            );
                        }
                    };
                    derivation_paths.push(derivation_path.to_path_buf());
                }
                let mut graph_roots = graph_roots.expect("stored graph requires temporary roots");
                for derivation_path in &derivation_paths {
                    if graph_roots
                        .retain(derivation_path.as_os_str().as_encoded_bytes())
                        .is_err()
                    {
                        return reject(
                            &mut output,
                            "gateway-store-retention",
                            "gateway store retention failed",
                        );
                    }
                }
                let build_span =
                    tracing::info_span!("worker.build", target_count = request.targets().len(),);
                let _build_span = build_span.enter();
                tracing::info!(
                    event = "worker.build.requested",
                    target_count = request.targets().len(),
                    "stored derivation build requested"
                );
                let mut substitution_counts = [0_usize; 4]; // attempted, hit, miss, error paths
                let mut substitution_elapsed = Duration::ZERO;
                let loaded = crate::service::activity::run("load-derivation", || {
                    BuildRequest::load_stored_builds_with_output_realization(
                        &derivation_paths,
                        store_export,
                        graph_roots.as_mut(),
                        backend_targets,
                        stored_build_limits,
                        &mut |path| {
                            crate::persistence::provisional_output(database, path)
                                .map_err(io::Error::other)
                        },
                        retain_original_derivations,
                        output_substitution,
                        &mut |paths| {
                            crate::service::activity::run("substitute-dependency", || {
                                disk_reserve
                                    .admit_build(disk_probe, &store_directory)
                                    .map_err(|error| io::Error::other(disk_reserve_error(error)))?;
                                substitution_counts[0] += paths.len();
                                let started = std::time::Instant::now();
                                let (realized, failure) = match store_substitution
                                    .realize_outputs(paths)
                                {
                                    Ok(realized) => (realized.valid, realized.failure),
                                    Err(error) => (std::collections::BTreeSet::new(), Some(error)),
                                };
                                substitution_elapsed += started.elapsed();
                                substitution_counts[1] += realized.len();
                                match failure {
                                    None => {
                                        substitution_counts[2] +=
                                            paths.len().saturating_sub(realized.len());
                                    }
                                    Some(error) => {
                                        if substitution_counts[3] == 0 {
                                            tracing::warn!(
                                                event = "gateway.stored_graph.substitution_failed",
                                                error_kind = ?error.kind(),
                                                failure_phase = crate::store::export::dependency_realization_failure_phase(&error)
                                                    .map(nix_worker_protocol::BuildPathsFailurePhase::as_str),
                                                "selected dependency output substitution failed; retaining execution branches"
                                            );
                                        }
                                        substitution_counts[3] +=
                                            paths.len().saturating_sub(realized.len());
                                    }
                                }
                                Ok(realized)
                            })
                        },
                    )
                });
                tracing::info!(
                    event = "gateway.stored_graph.substitution_completed",
                    attempted = substitution_counts[0],
                    hits = substitution_counts[1],
                    misses = substitution_counts[2],
                    errors = substitution_counts[3],
                    elapsed_ms = substitution_elapsed.as_millis() as u64,
                    "selected dependency output substitution completed"
                );
                let (admitted, graph_realizations, original_derivations) = match loaded {
                    Ok(admitted) => admitted,
                    Err(error) if error.kind() == io::ErrorKind::InvalidInput => {
                        return reject(
                            &mut output,
                            "unsupported-build-paths-with-results",
                            "unsupported BuildPathsWithResults request",
                        );
                    }
                    Err(error) => {
                        let dependency_result = crate::build::stored_load_dependency_result(&error);
                        let dependency_target = dependency_result
                            .as_ref()
                            .map(|result| String::from_utf8_lossy(&result.target).into_owned())
                            .unwrap_or_else(|| "none".to_owned());
                        tracing::error!(
                            event = "gateway.stored_build.failed",
                            phase = crate::build::stored_load_failure_phase(&error)
                                .map(crate::build::StoredLoadFailurePhase::as_str)
                                .unwrap_or("unknown"),
                            dependency_phase = crate::build::stored_load_dependency_phase(&error)
                                .map(nix_worker_protocol::BuildPathsFailurePhase::as_str)
                                .unwrap_or("none"),
                            dependency_target,
                            dependency_status =
                                dependency_result.as_ref().map(|result| result.status),
                            dependency_category = dependency_result
                                .as_ref()
                                .map(|result| result.category)
                                .unwrap_or("none"),
                            "stored build request loading failed"
                        );
                        return reject(
                            &mut output,
                            "invalid-build-paths-with-results",
                            "invalid BuildPathsWithResults request",
                        );
                    }
                };
                for target in request.targets() {
                    let path = target.split(|byte| *byte == b'!').next().unwrap_or(target);
                    if let Some(outputs) = graph_realizations.get(path)
                        && select_direct_store_outputs(target, outputs).is_err()
                    {
                        return reject(
                            &mut output,
                            "invalid-build-paths-with-results",
                            "invalid BuildPathsWithResults request",
                        );
                    }
                }
                let graph_outputs = admitted
                    .iter()
                    .flat_map(|build| build.expected_outputs().iter().map(|(_, path)| path))
                    .collect::<std::collections::BTreeSet<_>>();
                for build in &admitted {
                    for path in build.input_sources() {
                        if graph_outputs.contains(path) {
                            continue;
                        }
                        if crate::persistence::provisional_output(database, path)
                            .map_err(io::Error::other)?
                        {
                            continue;
                        }
                        if graph_roots.retain(path).is_err() {
                            return reject(
                                &mut output,
                                "gateway-store-retention",
                                "gateway store retention failed",
                            );
                        }
                    }
                }
                let paths = admitted
                    .iter()
                    .flat_map(|build| {
                        build
                            .expected_outputs()
                            .iter()
                            .map(|(_, path)| path.clone())
                    })
                    .collect::<Vec<_>>();
                let valid_outputs = store_query.query_valid_paths(&paths, false)?;
                let mut valid = std::collections::BTreeSet::new();
                for build in &admitted {
                    let mut ready = true;
                    for (_, path) in build.expected_outputs() {
                        if !valid_outputs.contains(path)
                            || crate::persistence::provisional_output(database, path)
                                .map_err(io::Error::other)?
                        {
                            ready = false;
                            break;
                        }
                    }
                    if ready {
                        valid.insert(build.derivation_path().to_vec());
                    }
                }
                let prefix_logs = admitted.len() > 1;
                let result = parallel::execute_graph(
                    parallel::GraphContext {
                        resources: &node_resources,
                        database,
                        session_id,
                        audit_subject,
                        quota_subject,
                        output_retention,
                        publication_policy,
                        output_substitution,
                        retain_original_derivations,
                        original_derivations: &original_derivations,
                        output_hook,
                        maximum_retained_input_bytes,
                        disk_reserve,
                        disk_probe,
                        store_directory: &store_directory,
                        scheduler: shared_build_scheduler,
                        scheduling_limits,
                        speculative_dependents: direct_store_speculative_dependents,
                        maximum_nodes: direct_store_max_concurrent_nodes,
                        disconnect_policy: running_disconnect_policy,
                        request_id: &direct_store_request_id,
                        keep_going,
                        continue_after_failure,
                        build_mode: request.build_mode(),
                        version: negotiated.version,
                        with_results,
                        targets: request.targets(),
                        prefix_logs,
                        request_started,
                    },
                    audit,
                    admitted,
                    &valid,
                    &graph_realizations,
                    graph_roots.as_mut(),
                    &mut output,
                    &mut cancellation_input,
                    parallel::GraphResult {
                        outcomes,
                        realizations: std::collections::BTreeMap::new(),
                        completed_outputs,
                        detached: false,
                        answered_early: false,
                        first_failure: None,
                    },
                );
                let result = match result {
                    Ok(result) => result,
                    Err(node::NodeSessionFatal::Reject { rejection, message }) => {
                        return reject(&mut output, rejection, &message);
                    }
                    Err(node::NodeSessionFatal::Io(error)) => return Err(error),
                    Err(node::NodeSessionFatal::Detached) => return Ok(()),
                };
                let failed = result.outcomes.values().any(|(status, _)| *status >= 3);
                if let Some(audit) = build_audit.as_ref() {
                    audit.completed(
                        if failed { "failed" } else { "succeeded" },
                        result.completed_outputs.into_iter().collect(),
                    );
                }
                if result.detached {
                    if !result.answered_early {
                        crate::service::metrics::build_request_finished(
                            request_started.elapsed(),
                            if failed { "failed" } else { "succeeded" },
                            failed.then_some("nix-build"),
                        );
                    }
                    return Ok(());
                }
                if !multiple && let Some(failure) = result.first_failure {
                    tracing::debug!(
                        event = "worker.response.boundary",
                        session_id,
                        request_id = direct_store_request_id,
                        channel = "direct-build-result",
                        phase = "start",
                        outcome = "build-failed",
                        status = failure.status
                    );
                    let response = if with_results {
                        nix_worker_protocol::write_build_failure_response(
                            &mut output,
                            negotiated.version,
                            Some(&request.targets()[0]),
                            failure.status,
                            &failure.message,
                        )
                    } else {
                        nix_worker_protocol::write_worker_error(&mut output, &failure.message)
                            .and_then(|()| output.flush())
                    };
                    tracing::debug!(event = "worker.response.boundary", session_id, request_id = direct_store_request_id, channel = "direct-build-result", phase = "complete", success = response.is_ok(), error_kind = ?response.as_ref().err().map(io::Error::kind));
                    response?;
                } else {
                    write_direct_store_response(
                        &mut output,
                        negotiated.version,
                        with_results,
                        request.targets(),
                        &result.outcomes,
                        &result.realizations,
                    )?;
                }
                crate::service::metrics::build_request_finished(
                    request_started.elapsed(),
                    if failed { "failed" } else { "succeeded" },
                    failed.then_some("nix-build"),
                );
            }
            Ok(WorkerOperation::EnsurePath) => {
                let request = match reader.complete_store_path_request() {
                    Ok(request) => request,
                    Err(_) => {
                        return reject(
                            &mut output,
                            "invalid-ensure-path",
                            "invalid EnsurePath request",
                        );
                    }
                };
                if crate::persistence::provisional_output(database, request.path())
                    .map_err(io::Error::other)?
                {
                    return reject(
                        &mut output,
                        "ensure-path",
                        "EnsurePath output awaits prerequisite validation",
                    );
                }
                let paths = [request.path().to_vec()];
                let valid = match store_query.query_valid_paths(&paths, false) {
                    Ok(valid) => valid,
                    Err(_) => {
                        return reject(
                            &mut output,
                            "ensure-path",
                            "EnsurePath validity query failed",
                        );
                    }
                };
                if valid != paths {
                    if store_substitution.ensure_path(request.path()).is_err() {
                        return reject(
                            &mut output,
                            "ensure-path",
                            "EnsurePath substitution failed",
                        );
                    }
                    if store_query.query_valid_paths(&paths, false).ok().as_deref()
                        != Some(paths.as_slice())
                    {
                        return reject(&mut output, "ensure-path", "EnsurePath output unavailable");
                    }
                }
                output.write_all(&nix_worker_protocol::STDERR_LAST.to_le_bytes())?;
                output.write_all(&1_u64.to_le_bytes())?;
                output.flush()?;
            }
            Ok(WorkerOperation::QueryDerivationOutputMap) => {
                let request = match reader.complete_store_path_request() {
                    Ok(request) => request,
                    Err(_) => {
                        return reject(
                            &mut output,
                            "invalid-output-map",
                            "invalid derivation output map request",
                        );
                    }
                };
                let path = match std::str::from_utf8(request.path()) {
                    Ok(path) if path.ends_with(".drv") => std::path::Path::new(path),
                    _ => {
                        return reject(
                            &mut output,
                            "invalid-output-map",
                            "invalid derivation output map request",
                        );
                    }
                };
                let outputs = match crate::build::stored_output_paths(path, store_export) {
                    Ok(outputs) => outputs,
                    Err(_) => {
                        return reject(
                            &mut output,
                            "output-map",
                            "derivation output map unavailable",
                        );
                    }
                };
                nix_worker_protocol::write_derivation_output_map_response(&mut output, &outputs)?;
            }
            Ok(WorkerOperation::QueryPathInfo) => {
                let request = match reader.complete_store_path_request() {
                    Ok(request) => request,
                    Err(_) => {
                        return reject(
                            &mut output,
                            "invalid-query-path-info",
                            "invalid QueryPathInfo request",
                        );
                    }
                };
                let path = match std::str::from_utf8(request.path()) {
                    Ok(path) => std::path::Path::new(path),
                    Err(_) => {
                        return reject(
                            &mut output,
                            "invalid-query-path-info",
                            "invalid QueryPathInfo request",
                        );
                    }
                };
                let provisional = crate::persistence::provisional_output(database, request.path())
                    .map_err(io::Error::other)?;
                let info = match if provisional {
                    Ok(None)
                } else {
                    crate::store::export::query_path_info(path, store_export)
                } {
                    Ok(info) => info,
                    Err(error) => {
                        tracing::error!(
                            event = "worker.query_path_info.failed",
                            reason = execution_error_reason(&error),
                            diagnostic = %error,
                            "gateway store QueryPathInfo failed"
                        );
                        return reject(
                            &mut output,
                            "query-path-info-store-failure",
                            "QueryPathInfo store query failed",
                        );
                    }
                };
                let valid = info.is_some();
                output.write_all(&nix_worker_protocol::STDERR_LAST.to_le_bytes())?;
                if let Some(info) = info {
                    let references = info
                        .references
                        .iter()
                        .map(|path| path.as_os_str().as_encoded_bytes().to_vec())
                        .collect::<Vec<_>>();
                    let deriver = info
                        .deriver
                        .as_ref()
                        .map(|path| path.as_os_str().as_encoded_bytes());
                    let nar_hash_hex = info
                        .nar_hash
                        .iter()
                        .map(|byte| format!("{byte:02x}"))
                        .collect::<String>();
                    let signatures = info
                        .signatures
                        .iter()
                        .map(|signature| {
                            String::from_utf8(signature.clone()).map_err(|_| {
                                io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    "store signature is not UTF-8",
                                )
                            })
                        })
                        .collect::<io::Result<Vec<_>>>()?;
                    nix_worker_protocol::write_query_path_info_response(
                        &mut output,
                        negotiated.version,
                        Some(nix_worker_protocol::PathInfoResponse {
                            deriver,
                            nar_hash_hex: &nar_hash_hex,
                            references: &references,
                            registration_time: 0,
                            nar_size: info.nar_size,
                            ultimate: false,
                            signatures: &signatures,
                            content_address: info.content_address.as_deref(),
                        }),
                    )?;
                } else {
                    nix_worker_protocol::write_query_path_info_response(
                        &mut output,
                        negotiated.version,
                        None,
                    )?;
                }
                let flushing = std::time::Instant::now();
                output.flush()?;
                tracing::debug!(
                    event = "worker.query_path_info.response_flushed",
                    elapsed_us = flushing.elapsed().as_micros() as u64
                );
                tracing::info!(
                    event = "worker.query_path_info.completed",
                    valid,
                    "QueryPathInfo request completed"
                );
            }
            Ok(WorkerOperation::NarFromPath) => {
                tracing::debug!(
                    event = "worker.transfer.boundary",
                    session_id,
                    channel = "download",
                    phase = "start"
                );
                let request = match reader.complete_store_path_request() {
                    Ok(request) => request,
                    Err(_) => {
                        return reject(
                            &mut output,
                            "invalid-nar-from-path",
                            "invalid NarFromPath request",
                        );
                    }
                };
                let path = match std::str::from_utf8(request.path()) {
                    Ok(path) => std::path::Path::new(path),
                    Err(_) => {
                        return reject(
                            &mut output,
                            "invalid-nar-from-path",
                            "invalid NarFromPath request",
                        );
                    }
                };
                if crate::persistence::provisional_output(database, request.path())
                    .map_err(io::Error::other)?
                {
                    return reject(
                        &mut output,
                        "provisional-output",
                        "output prerequisite validation incomplete",
                    );
                }
                object_counts.admit_outbound(transfer_limits.maximum_outbound_session_objects)?;
                let _permit = object_admission.admit_outbound()?;
                output.write_all(&nix_worker_protocol::STDERR_LAST.to_le_bytes())?;
                let (verified, first_byte_us, write_elapsed_us, write_call_count) = {
                    let mut transfer_output = telchar_telemetry::TransferIo::new(
                        &mut output,
                        telchar_telemetry::TransferSide::Destination,
                    );
                    let mut measured_output = NarResponseWriter::new(&mut transfer_output);
                    let verified =
                        match crate::store::export::export_verified_nar_with_limits_and_rate(
                            path,
                            &mut measured_output,
                            store_export,
                            transfer_limits,
                            &mut outbound_budget,
                            rate_admission,
                        ) {
                            Ok(verified) => verified,
                            Err(error) => {
                                tracing::debug!(event = "worker.transfer.boundary", session_id, channel = "download", phase = "complete", success = false, error_kind = ?error.kind());
                                tracing::error!(
                                    event = "worker.nar_from_path.failed",
                                    reason = execution_error_reason(&error),
                                    "gateway store NarFromPath failed"
                                );
                                return Err(error);
                            }
                        };
                    (
                        verified,
                        measured_output.first_byte_us(),
                        measured_output.elapsed_us(),
                        measured_output.write_call_count(),
                    )
                };
                let flushing = std::time::Instant::now();
                let flushed = output.flush();
                tracing::debug!(event = "worker.transfer.boundary", session_id, channel = "download", phase = "complete", success = flushed.is_ok(), error_kind = ?flushed.as_ref().err().map(io::Error::kind), nar_bytes = verified.nar_size);
                flushed?;
                tracing::debug!(
                    event = "worker.nar_from_path.transport.completed",
                    path = %path.display(),
                    nar_size = verified.nar_size,
                    first_byte_us,
                    write_elapsed_us,
                    write_call_count,
                    flush_elapsed_us = flushing.elapsed().as_micros() as u64
                );
                tracing::info!(
                    event = "worker.nar_from_path.completed",
                    nar_size = verified.nar_size,
                    "NarFromPath request completed"
                );
            }
            Ok(WorkerOperation::AddMultipleToStore) => {
                let mut disk_rejection = None;
                let staging_directory = store_import.staging_directory().map(Path::to_path_buf);
                let request = match reader.complete_add_multiple_to_store(
                    negotiated.version,
                    |info, source| {
                        let already_valid = audit.and_then(|_| {
                            store_query
                                .query_valid_paths(&[info.path().to_vec()], false)
                                .map(|paths| paths.iter().any(|path| path == info.path()))
                                .ok()
                        });
                        let result = (|| {
                            object_counts
                                .admit_inbound(transfer_limits.maximum_inbound_session_objects)?;
                            let _permit = object_admission.admit_inbound()?;
                            let _disk_reservation =
                                if let Some(staging_directory) = staging_directory.as_deref() {
                                    match disk_reserve.reserve_transfer(
                                        disk_probe,
                                        &store_directory,
                                        staging_directory,
                                        info.nar_size(),
                                    ) {
                                        Ok(reservation) => Some(reservation),
                                        Err(error) => {
                                            disk_reserve_rejected("transfer", disk_reserve, error);
                                            disk_rejection = Some(error);
                                            return Err(io::Error::other("disk reserve rejected"));
                                        }
                                    }
                                } else {
                                    None
                                };
                            let mut limited =
                                crate::service::transfer_limits::LimitedReader::with_rate(
                                    source,
                                    transfer_limits.maximum_object_bytes,
                                    &mut inbound_budget,
                                    rate_admission.clone(),
                                );
                            store_import.import(info, &mut limited)
                        })();
                        if let Some(audit) = audit {
                            audit.upload(info, already_valid, &result);
                        }
                        result
                    },
                ) {
                    Ok(request) => request,
                    Err(error) => {
                        if let Some(error) = disk_rejection {
                            return reject(
                                &mut output,
                                "gateway-disk-reserve",
                                disk_reserve_error(error),
                            );
                        }
                        tracing::error!(
                            event = "worker.operation.rejected",
                            rejection = "invalid-add-multiple-to-store",
                            reason = error.to_string(),
                            "AddMultipleToStore request rejected"
                        );
                        return reject(
                            &mut output,
                            "invalid-add-multiple-to-store",
                            "invalid AddMultipleToStore request",
                        );
                    }
                };
                output.write_all(&nix_worker_protocol::STDERR_LAST.to_le_bytes())?;
                output.flush()?;
                tracing::info!(
                    event = "worker.add_multiple_to_store.completed",
                    object_count = request.object_count(),
                    repair = request.repair(),
                    dont_check_signatures = request.dont_check_signatures(),
                    "AddMultipleToStore request completed"
                );
            }
            Ok(WorkerOperation::QueryMissing) => {
                let request = match reader.complete_query_missing() {
                    Ok(request) => request,
                    Err(error) => {
                        tracing::error!(
                            event = "worker.operation.rejected",
                            rejection = "invalid-query-missing",
                            reason = error.to_string(),
                            "QueryMissing request rejected"
                        );
                        return reject(
                            &mut output,
                            "invalid-query-missing",
                            "invalid QueryMissing request",
                        );
                    }
                };
                let requested_count = request.targets().len();
                let mut missing = match store_query.query_missing(request.targets()) {
                    Ok(missing) => missing,
                    Err(error) => {
                        tracing::error!(
                            event = "worker.query_missing.failed",
                            reason = error.to_string(),
                            "gateway store QueryMissing failed"
                        );
                        return reject(
                            &mut output,
                            "query-missing-store-failure",
                            "QueryMissing store query failed",
                        );
                    }
                };
                for target in request.targets() {
                    let path = target.split(|byte| *byte == b'!').next().unwrap_or(target);
                    if path.ends_with(b".drv")
                        && !missing
                            .unknown
                            .iter()
                            .any(|entry| entry == path || entry == target)
                    {
                        let path_text = std::str::from_utf8(path).map_err(io::Error::other)?;
                        let mut roots = store_export.temporary_roots()?;
                        let graph = BuildRequest::load_stored_builds_with_realizations(
                            &[std::path::PathBuf::from(path_text)],
                            store_export,
                            roots.as_mut(),
                            backend_targets,
                            stored_build_limits,
                            &mut |output| {
                                crate::persistence::provisional_output(database, output)
                                    .map_err(io::Error::other)
                            },
                        );
                        let (builds, _) = match graph {
                            Ok(graph) => graph,
                            Err(_) => {
                                return reject(
                                    &mut output,
                                    "query-missing-graph",
                                    "QueryMissing derivation graph unavailable",
                                );
                            }
                        };
                        for build in builds {
                            let provisional = build.expected_outputs().iter().try_fold(
                                false,
                                |found, (_, output)| {
                                    crate::persistence::provisional_output(database, output)
                                        .map(|pending| found || pending)
                                        .map_err(io::Error::other)
                                },
                            )?;
                            if provisional
                                && !missing
                                    .will_build
                                    .iter()
                                    .any(|entry| entry == build.derivation_path())
                            {
                                missing.will_build.push(build.derivation_path().to_vec());
                            }
                        }
                    }
                    let provisional =
                        if path.ends_with(b".drv") {
                            let path = std::str::from_utf8(path).map_err(io::Error::other)?;
                            match crate::persistence::read_shared_build(database, path)
                                .map_err(io::Error::other)?
                            {
                                Some(build) => build.expected_outputs.iter().try_fold(
                                    false,
                                    |found, output| {
                                        crate::persistence::provisional_output(
                                            database,
                                            output.as_bytes(),
                                        )
                                        .map(|pending| found || pending)
                                        .map_err(io::Error::other)
                                    },
                                )?,
                                None => false,
                            }
                        } else {
                            crate::persistence::provisional_output(database, path)
                                .map_err(io::Error::other)?
                        };
                    if provisional {
                        missing.will_substitute.retain(|entry| entry != path);
                        missing.unknown.retain(|entry| entry != path);
                        if path.ends_with(b".drv") {
                            if !missing.will_build.iter().any(|entry| entry == path) {
                                missing.will_build.push(path.to_vec());
                            }
                        } else if !missing.unknown.iter().any(|entry| entry == path) {
                            missing.unknown.push(path.to_vec());
                        }
                    }
                }
                output.write_all(&nix_worker_protocol::STDERR_LAST.to_le_bytes())?;
                nix_worker_protocol::write_query_missing_response(
                    &mut output,
                    &missing.will_build,
                    &missing.will_substitute,
                    &missing.unknown,
                    missing.download_size,
                    missing.nar_size,
                )?;
                output.flush()?;
                tracing::info!(
                    event = "worker.query_missing.completed",
                    requested_count,
                    will_build_count = missing.will_build.len(),
                    will_substitute_count = missing.will_substitute.len(),
                    unknown_count = missing.unknown.len(),
                    "QueryMissing request completed"
                );
            }
            Ok(WorkerOperation::QueryValidPaths) => {
                let decoding =
                    tracing::enabled!(tracing::Level::TRACE).then(std::time::Instant::now);
                let request = match reader.complete_query_valid_paths(negotiated.version) {
                    Ok(request) => request,
                    Err(error) => {
                        tracing::error!(
                            event = "worker.operation.rejected",
                            rejection = "invalid-query-valid-paths",
                            reason = error.to_string(),
                            "QueryValidPaths request rejected"
                        );
                        return reject(
                            &mut output,
                            "invalid-query-valid-paths",
                            "invalid QueryValidPaths request",
                        );
                    }
                };
                let requested_count = request.paths().len();
                tracing::trace!(
                    event = "worker.query_valid_paths.decoded",
                    elapsed_us = decoding.map(|start| start.elapsed().as_micros() as u64),
                    requested_count
                );
                let querying =
                    tracing::enabled!(tracing::Level::TRACE).then(std::time::Instant::now);
                let valid_paths =
                    match store_query.query_valid_paths(request.paths(), request.substitute()) {
                        Ok(paths) => paths,
                        Err(error) => {
                            tracing::error!(
                                event = "worker.query_valid_paths.failed",
                                reason = error.to_string(),
                                "gateway store QueryValidPaths failed"
                            );
                            return reject(
                                &mut output,
                                "query-valid-paths-store-failure",
                                "QueryValidPaths store query failed",
                            );
                        }
                    };
                let valid_paths = valid_paths
                    .into_iter()
                    .filter_map(|path| {
                        match crate::persistence::provisional_output(database, &path) {
                            Ok(false) => Some(Ok(path)),
                            Ok(true) => None,
                            Err(error) => Some(Err(io::Error::other(error))),
                        }
                    })
                    .collect::<io::Result<Vec<_>>>()?;
                tracing::trace!(
                    event = "worker.query_valid_paths.queried",
                    elapsed_us = querying.map(|start| start.elapsed().as_micros() as u64),
                    valid_count = valid_paths.len()
                );
                let responding =
                    tracing::enabled!(tracing::Level::TRACE).then(std::time::Instant::now);
                output.write_all(&nix_worker_protocol::STDERR_LAST.to_le_bytes())?;
                write_query_valid_paths_response(&mut output, &valid_paths)?;
                tracing::trace!(
                    event = "worker.query_valid_paths.written",
                    elapsed_us = responding.map(|start| start.elapsed().as_micros() as u64)
                );
                output.flush()?;
                tracing::trace!(
                    event = "worker.query_valid_paths.flushed",
                    elapsed_us = responding.map(|start| start.elapsed().as_micros() as u64)
                );
                tracing::info!(
                    event = "worker.query_valid_paths.completed",
                    requested_count,
                    valid_count = valid_paths.len(),
                    "QueryValidPaths request completed"
                );
            }
            Ok(WorkerOperation::SetOptions) => {
                match reader.complete_set_options() {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::TimedOut => {
                        tracing::error!(
                            event = "worker.session.timed_out",
                            "worker protocol session timed out"
                        );
                        return Ok(());
                    }
                    Err(_) => {
                        return reject(
                            &mut output,
                            "invalid-set-options",
                            "invalid SetOptions request",
                        );
                    }
                }
                output.write_all(&nix_worker_protocol::STDERR_LAST.to_le_bytes())?;
                output.flush()?;
                tracing::info!(
                    event = "worker.set_options.completed",
                    "SetOptions request completed"
                );
            }
            Ok(operation) => {
                tracing::error!(
                    event = "worker.operation.unsupported",
                    operation = ?operation,
                    "recognized worker operation is unsupported"
                );
                return reject(
                    &mut output,
                    "recognized-unsupported",
                    "unsupported worker operation",
                );
            }
        }
    }
}

struct NarResponseWriter<'a, W> {
    output: &'a mut W,
    started: std::time::Instant,
    first_byte_us: Option<u64>,
    write_elapsed_us: u64,
    write_call_count: u64,
}

impl<'a, W> NarResponseWriter<'a, W> {
    fn new(output: &'a mut W) -> Self {
        Self {
            output,
            started: std::time::Instant::now(),
            first_byte_us: None,
            write_elapsed_us: 0,
            write_call_count: 0,
        }
    }

    fn first_byte_us(&self) -> Option<u64> {
        self.first_byte_us
    }

    fn elapsed_us(&self) -> u64 {
        self.write_elapsed_us
    }

    fn write_call_count(&self) -> u64 {
        self.write_call_count
    }
}

impl<W: Write> Write for NarResponseWriter<'_, W> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        if !buffer.is_empty() && self.first_byte_us.is_none() {
            self.first_byte_us = Some(self.started.elapsed().as_micros() as u64);
        }
        let started = std::time::Instant::now();
        let written = self.output.write(buffer)?;
        self.write_elapsed_us += started.elapsed().as_micros() as u64;
        self.write_call_count += 1;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.output.flush()
    }
}

fn admission_input_closure(
    store: &mut dyn crate::store::closure::StoreClosureBackend,
    roots: &[Vec<u8>],
    retained: Option<Vec<crate::store::closure::ClosurePath>>,
) -> io::Result<Vec<crate::store::closure::ClosurePath>> {
    match retained {
        Some(closure) => Ok(closure),
        None => store.input_closure(roots),
    }
}

fn run_cached_output_phase<T>(
    phase: &'static str,
    operation: impl FnOnce() -> io::Result<T>,
) -> io::Result<T> {
    let started = std::time::Instant::now();
    let span = tracing::info_span!(
        "cached_output.phase",
        phase,
        outcome = tracing::field::Empty
    );
    let _entered = span.enter();
    tracing::debug!(event = "cached_output.phase.started", phase);
    let result = operation();
    let elapsed = started.elapsed();
    let outcome = if result.is_ok() { "success" } else { "failure" };
    span.record("outcome", outcome);
    opentelemetry::global::meter("telchar")
        .f64_histogram("telchar.build.cached_output.phase.duration")
        .with_unit("s")
        .build()
        .record(
            elapsed.as_secs_f64(),
            &[
                opentelemetry::KeyValue::new("phase", phase),
                opentelemetry::KeyValue::new("outcome", outcome),
            ],
        );
    let elapsed_ms = elapsed.as_millis() as u64;
    match &result {
        Ok(_) => tracing::debug!(event = "cached_output.phase.completed", phase, elapsed_ms),
        Err(error) => tracing::warn!(
            event = "cached_output.phase.failed",
            phase,
            elapsed_ms,
            error_kind = ?error.kind()
        ),
    }
    result
}

#[allow(clippy::too_many_arguments)]
fn return_cached_outputs<Q: QueryValidPathsStore + ?Sized>(
    request: &BuildRequest,
    session_id: &str,
    database: &crate::persistence::Database,
    store_query: &mut Q,
    store_export: &mut dyn crate::store::export::StoreExportBackend,
    store_retention: &mut dyn crate::store::retention::StoreRetentionBackend,
    retention: Duration,
    audit_subject: &str,
    quota_subject: &str,
) -> io::Result<bool> {
    let derivation_path = std::str::from_utf8(request.derivation_path())
        .map_err(|_| io::Error::other("invalid derivation path"))?;
    let Some(build) = run_cached_output_phase("lookup", || {
        crate::persistence::read_shared_build(database, derivation_path)
            .map_err(|_| io::Error::other("cached build lookup failed"))
    })?
    else {
        tracing::debug!(
            event = "worker.build.cache_decision",
            session_id,
            derivation_path,
            decision = "miss",
            reason = "no-record"
        );
        return Ok(false);
    };
    if build.state != crate::persistence::SharedBuildState::Succeeded {
        tracing::debug!(event = "worker.build.cache_decision", session_id, derivation_path, decision = "miss", reason = "not-succeeded", state = ?build.state);
        return Ok(false);
    }
    let incoming_digest = request.shared_build_digest();
    if build.request_digest != incoming_digest || build.build_request.as_ref() != Some(request) {
        let persisted = build.build_request.as_ref();
        let differing_fields = request.differing_fields(persisted);
        let incoming_inputs = request
            .input_sources()
            .iter()
            .collect::<std::collections::BTreeSet<_>>();
        let persisted_inputs = persisted.map(|request| {
            request
                .input_sources()
                .iter()
                .collect::<std::collections::BTreeSet<_>>()
        });
        let incoming_only_input_count = persisted_inputs
            .as_ref()
            .map(|inputs| incoming_inputs.difference(inputs).count());
        let persisted_only_input_count = persisted_inputs
            .as_ref()
            .map(|inputs| inputs.difference(&incoming_inputs).count());
        let digest_hex = |digest: &[u8; 32]| {
            digest
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        };
        tracing::debug!(
            event = "worker.build.cache_decision",
            session_id,
            derivation_path,
            decision = "reject",
            reason = "identity-mismatch"
        );
        tracing::warn!(
            event = "worker.build.cache_identity_mismatch", session_id,
            derivation_path,
            digest_matches = build.request_digest == incoming_digest,
            request_matches = persisted == Some(request),
            differing_fields = ?differing_fields,
            incoming_input_count = request.input_sources().len(),
            persisted_input_count = ?persisted.map(|request| request.input_sources().len()),
            incoming_only_input_count = ?incoming_only_input_count,
            persisted_only_input_count = ?persisted_only_input_count,
            incoming_digest = %digest_hex(&incoming_digest),
            persisted_digest = %digest_hex(&build.request_digest),
            "cached build request identity mismatch"
        );
        return Err(io::Error::other("cached build request identity mismatch"));
    }
    let result = durable_shared_build_result(&build)?;
    if result.outputs() != request.expected_outputs() {
        tracing::debug!(
            event = "worker.build.cache_decision",
            session_id,
            derivation_path,
            decision = "reject",
            reason = "output-identity-mismatch"
        );
        return Err(io::Error::other("cached build output identity mismatch"));
    }
    let output_leases = result
        .outputs()
        .iter()
        .map(|(_, path)| {
            std::str::from_utf8(path)
                .map(|path| (output_lease_id(), path.to_owned()))
                .map_err(|_| io::Error::other("invalid cached output path"))
        })
        .collect::<io::Result<Vec<_>>>()?;
    let entries = output_leases
        .iter()
        .map(|(id, path)| crate::store::retention::RetentionEntry::new(id, path))
        .collect::<Vec<_>>();
    let expected_paths = request
        .expected_outputs()
        .iter()
        .map(|(_, path)| path.clone())
        .collect::<Vec<_>>();
    let valid_paths = run_cached_output_phase("validity", || {
        store_query.query_valid_paths(&expected_paths, false)
    })?;
    if valid_paths.len() != expected_paths.len()
        || expected_paths
            .iter()
            .any(|path| !valid_paths.contains(path))
    {
        tracing::debug!(
            event = "worker.build.cache_decision",
            session_id,
            derivation_path,
            decision = "miss",
            reason = "outputs-not-valid",
            expected_count = expected_paths.len(),
            valid_count = valid_paths.len()
        );
        return Ok(false);
    }
    // Roots protect the output closure while it is validated and retained for retrieval.
    let retained = run_cached_output_phase("retention", || store_retention.retain(&entries))?;
    let persisted = (|| {
        run_cached_output_phase("integrity", || {
            validate_build_outputs(&result, request, store_export)
        })?;
        let request_id = build_request_id();
        run_cached_output_phase("request", || {
            crate::persistence::create_build_request(
                database,
                &request_id,
                derivation_path,
                request.system(),
                audit_subject,
                quota_subject,
            )
            .map_err(|_| io::Error::other("cached build request persistence failed"))
        })?;
        run_cached_output_phase("lease", || {
            crate::persistence::create_request_output_leases(
                database,
                &request_id,
                retention,
                &output_leases,
            )
            .map_err(|_| io::Error::other("cached output retention persistence failed"))
        })?;
        Ok::<(), io::Error>(())
    })();
    if let Err(error) = persisted {
        tracing::debug!(event = "worker.build.cache_decision", session_id, derivation_path, decision = "reject", reason = "validation-or-retention-failed", error_kind = ?error.kind());
        store_retention.rollback(&retained)?;
        return Err(error);
    }
    tracing::debug!(
        event = "worker.build.cache_decision",
        session_id,
        derivation_path,
        decision = "hit",
        reason = "identity-and-outputs-validated",
        output_count = expected_paths.len()
    );
    Ok(true)
}

fn select_direct_store_outputs(
    target: &[u8],
    outputs: &[nix_worker_protocol::BuildOutput],
) -> io::Result<Vec<nix_worker_protocol::BuildOutput>> {
    let Some(index) = target.iter().position(|byte| *byte == b'!') else {
        return Ok(outputs.to_vec());
    };
    let selected = &target[index + 1..];
    if selected == b"*" {
        return Ok(outputs.to_vec());
    }
    selected
        .split(|byte| *byte == b',')
        .map(|name| {
            outputs
                .iter()
                .find(|output| output.name().as_bytes() == name)
                .cloned()
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "unknown selected derivation output",
                    )
                })
        })
        .collect()
}

fn write_direct_store_response(
    output: &mut impl Write,
    version: nix_worker_protocol::WorkerVersion,
    with_results: bool,
    targets: &[Vec<u8>],
    outcomes: &std::collections::BTreeMap<Vec<u8>, (u64, String)>,
    realizations: &std::collections::BTreeMap<Vec<u8>, Vec<nix_worker_protocol::BuildOutput>>,
) -> io::Result<()> {
    tracing::debug!(
        event = "worker.response.boundary",
        channel = "direct-build-result",
        phase = "start",
        target_count = targets.len(),
        outcome_count = outcomes.len(),
        with_results
    );
    let response = (|| {
        if with_results {
            let selected = targets
                .iter()
                .map(|target| {
                    let path = target.split(|byte| *byte == b'!').next().unwrap_or(target);
                    match realizations.get(path) {
                        Some(outputs) => select_direct_store_outputs(target, outputs),
                        None => Ok(Vec::new()),
                    }
                })
                .collect::<io::Result<Vec<_>>>()?;
            let results = targets
                .iter()
                .zip(&selected)
                .filter_map(|(target, outputs)| {
                    let path = target.split(|byte| *byte == b'!').next().unwrap_or(target);
                    outcomes.get(path).map(|(status, message)| {
                        nix_worker_protocol::BuildPathResult {
                            target,
                            status: *status,
                            message,
                            outputs,
                        }
                    })
                });
            nix_worker_protocol::write_build_paths_with_results_response(output, version, results)
        } else {
            let failed_paths = targets
                .iter()
                .filter_map(|target| {
                    let path = target.split(|byte| *byte == b'!').next().unwrap_or(target);
                    match outcomes.get(path) {
                        Some((status, _)) if *status < 3 => None,
                        _ => Some(String::from_utf8_lossy(path).into_owned()),
                    }
                })
                .collect::<std::collections::BTreeSet<_>>();
            if failed_paths.is_empty() {
                output.write_all(&nix_worker_protocol::STDERR_LAST.to_le_bytes())?;
                output.write_all(&1_u64.to_le_bytes())?;
            } else {
                nix_worker_protocol::write_worker_error(
                    output,
                    &format!(
                        "build of \u{1b}[35;1m{}\u{1b}[0m failed",
                        failed_paths
                            .iter()
                            .map(|path| format!("'{path}'"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                )?;
            }
            output.flush()
        }
    })();
    tracing::debug!(event = "worker.response.boundary", channel = "direct-build-result", phase = "complete", success = response.is_ok(), error_kind = ?response.as_ref().err().map(io::Error::kind));
    response
}

fn dependency_failure_message(build: &BuildRequest) -> String {
    format!(
        "Cannot build '\u{1b}[35;1m{}\u{1b}[0m'.\nReason: \u{1b}[31;1m1 dependency failed\u{1b}[0m.\nOutput paths:\n{}",
        String::from_utf8_lossy(build.derivation_path()),
        build
            .expected_outputs()
            .iter()
            .map(|(_, path)| format!("  \u{1b}[35;1m{}\u{1b}[0m", String::from_utf8_lossy(path)))
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

fn build_request_id() -> String {
    format!(
        "request-{:x}-{:x}-{:x}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
        BUILD_REQUEST_SEQUENCE.fetch_add(1, Ordering::Relaxed),
    )
}

fn derivation_lease_id() -> String {
    format!(
        "lease-{:x}-{:x}-{:x}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
        DERIVATION_LEASE_SEQUENCE.fetch_add(1, Ordering::Relaxed),
    )
}

fn output_lease_id() -> String {
    format!(
        "output-{:x}-{:x}-{:x}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
        OUTPUT_LEASE_SEQUENCE.fetch_add(1, Ordering::Relaxed),
    )
}

fn retention_batch_event(
    operation: &'static str,
    purpose: &'static str,
    path_count: usize,
    result: &'static str,
    failure_class: Option<&'static str>,
) {
    tracing::info!(
        event = "gateway.store_retention",
        operation,
        purpose,
        path_count,
        result,
        failure_class,
        "gateway store retention batch completed"
    );
}

fn disk_reserve_error(error: crate::service::disk_reserve::AdmissionFailure) -> &'static str {
    match error.reason() {
        crate::service::disk_reserve::RejectionReason::InsufficientSpace => {
            "gateway disk reserve exceeded"
        }
        crate::service::disk_reserve::RejectionReason::ProbeFailed
        | crate::service::disk_reserve::RejectionReason::ArithmeticOverflow => {
            "gateway disk reserve check failed"
        }
    }
}

fn disk_reserve_rejected(
    operation: &'static str,
    reserve: crate::service::disk_reserve::DiskReserve,
    error: crate::service::disk_reserve::AdmissionFailure,
) {
    let reason = match error.reason() {
        crate::service::disk_reserve::RejectionReason::InsufficientSpace => "insufficient-space",
        crate::service::disk_reserve::RejectionReason::ProbeFailed => "probe-failed",
        crate::service::disk_reserve::RejectionReason::ArithmeticOverflow => "arithmetic-overflow",
    };
    if let Some(available_bytes) = error.available_bytes() {
        tracing::warn!(
            event = "worker.disk_reserve.rejected",
            operation,
            filesystem = error.filesystem(),
            configured_reserve_bytes = reserve.bytes(),
            required_bytes = error.required_bytes(),
            available_bytes,
            reason,
            "gateway disk reserve rejected admission"
        );
    } else {
        tracing::warn!(
            event = "worker.disk_reserve.rejected",
            operation,
            filesystem = error.filesystem(),
            configured_reserve_bytes = reserve.bytes(),
            required_bytes = error.required_bytes(),
            reason,
            "gateway disk reserve rejected admission"
        );
    }
}

fn release_attached_request_leases(
    store_retention: &mut dyn crate::store::retention::StoreRetentionBackend,
    database: &crate::persistence::Database,
    session_id: &str,
    request_id: &str,
) -> io::Result<()> {
    let released =
        crate::persistence::detach_request_and_release_leases(database, session_id, request_id)
            .map_err(|error| {
                tracing::warn!(
                    event = "database.request_lease_release.failed",
                    operation = "detach-release",
                    failure_class = error.failure().as_str(),
                    "request lease release failed"
                );
                io::Error::other("store lease state operation failed")
            })?;
    release_committed_request_roots(store_retention, &released.leases)
}

fn release_unattached_request_leases(
    store_retention: &mut dyn crate::store::retention::StoreRetentionBackend,
    database: &crate::persistence::Database,
    request_id: &str,
) -> io::Result<()> {
    let released = crate::persistence::release_unattached_request_leases(database, request_id)
        .map_err(|error| {
            tracing::warn!(
                event = "database.request_lease_release.failed",
                operation = "unattached-release",
                failure_class = error.failure().as_str(),
                "request lease release failed"
            );
            io::Error::other("store lease state operation failed")
        })?;
    release_committed_request_roots(store_retention, &released.leases)
}

fn release_committed_request_roots(
    store_retention: &mut dyn crate::store::retention::StoreRetentionBackend,
    leases: &[crate::persistence::StoreLeaseRecord],
) -> io::Result<()> {
    let entries = leases
        .iter()
        .map(|lease| {
            crate::store::retention::ReleasedRetentionEntry::new(
                lease.lease_id.clone(),
                lease.store_path.clone(),
            )
        })
        .collect::<Vec<_>>();
    store_retention.release(&entries).map_err(|_| {
        tracing::warn!(
            event = "gateway.request_lease_release.failed",
            operation = "detach-release",
            failure_class = "retention",
            "request root release failed"
        );
        io::Error::other("gateway store retention failed")
    })
}

fn wait_for_shared_build_terminal(
    database: &crate::persistence::Database,
    derivation_path: &str,
) -> io::Result<()> {
    match wait_for_shared_build_terminal_state(database, derivation_path, Duration::from_secs(30))?
    {
        crate::persistence::SharedBuildState::Succeeded => Ok(()),
        _ => Err(io::Error::other("shared BuildDerivation execution failed")),
    }
}

fn wait_for_shared_build_terminal_state(
    database: &crate::persistence::Database,
    derivation_path: &str,
    timeout: Duration,
) -> io::Result<crate::persistence::SharedBuildState> {
    crate::service::activity::run("await-terminal", || {
        let deadline = std::time::Instant::now()
            .checked_add(timeout)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "shared build wait is invalid")
            })?;
        loop {
            let build = crate::persistence::read_shared_build(database, derivation_path)
                .map_err(|error| io::Error::other(shared_build_error_message(&error)))?
                .ok_or_else(|| io::Error::other("shared build is missing"))?;
            match build.state {
                crate::persistence::SharedBuildState::Succeeded
                | crate::persistence::SharedBuildState::Failed => return Ok(build.state),
                crate::persistence::SharedBuildState::Claimed
                | crate::persistence::SharedBuildState::Running
                | crate::persistence::SharedBuildState::Collecting
                | crate::persistence::SharedBuildState::Provisional => {}
            }
            if std::time::Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "shared build completion timed out",
                ));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    })
}

fn substitute_build_outputs(
    store: &mut dyn crate::store::substitution::StoreSubstitutionBackend,
    expected_outputs: &[(Vec<u8>, Vec<u8>)],
) -> Option<crate::backend::BuildResult> {
    for (_, path) in expected_outputs {
        if let Err(error) = store.ensure_path(path) {
            if error.kind() == io::ErrorKind::NotFound {
                tracing::trace!(
                    event = "worker.build_derivation.substitution_missed",
                    "BuildDerivation output is not available from substituters"
                );
            } else {
                tracing::warn!(
                    event = "worker.build_derivation.substitution_failed",
                    error_kind = ?error.kind(),
                    failure_phase = crate::store::export::dependency_realization_failure_phase(&error)
                        .map(nix_worker_protocol::BuildPathsFailurePhase::as_str),
                    "BuildDerivation output substitution failed; falling back to execution"
                );
            }
            return None;
        }
    }
    crate::backend::BuildResult::new(
        crate::backend::BuildStatus::AlreadyValid,
        expected_outputs.to_vec(),
        crate::backend::OutputTrust::TrustedExecutor,
    )
    .ok()
}

fn validate_build_outputs(
    result: &crate::backend::BuildResult,
    request: &crate::build::BuildRequest,
    store_export: &mut dyn crate::store::export::StoreExportBackend,
) -> io::Result<Vec<String>> {
    tracing::debug!(event = "worker.build.output_validation", derivation_path = %String::from_utf8_lossy(request.derivation_path()), phase = "start", expected_count = request.expected_outputs().len(), actual_count = result.outputs().len());
    let paths = result
        .outputs()
        .iter()
        .map(|(_, path)| {
            std::str::from_utf8(path)
                .map(str::to_owned)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid output path"))
        })
        .collect::<io::Result<Vec<_>>>()?;
    for (path, authority) in paths.iter().zip(request.output_authorities()) {
        if path.as_bytes() != authority.path() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "build output authority mismatch",
            ));
        }
        crate::store::export::validate_store_output_content(
            Path::new(path),
            authority.expected_content_address().as_deref(),
            store_export,
        )?;
    }
    tracing::debug!(event = "worker.build.output_validation", derivation_path = %String::from_utf8_lossy(request.derivation_path()), phase = "complete", output_count = paths.len());
    Ok(paths)
}

fn durable_shared_build_result(
    build: &crate::persistence::SharedBuild,
) -> io::Result<crate::backend::BuildResult> {
    if build.state == crate::persistence::SharedBuildState::Failed {
        let failure = build
            .result_metadata
            .as_ref()
            .and_then(|metadata| metadata.get("nix_failure"))
            .ok_or_else(|| io::Error::other("shared build failed"))?;
        let failure = serde_json::from_value(failure.clone())
            .map_err(|_| io::Error::other("invalid shared build failure"))?;
        return crate::backend::BuildResult::failed(failure);
    }
    if build.state != crate::persistence::SharedBuildState::Succeeded {
        return Err(io::Error::other("shared build is not complete"));
    }
    let metadata = build
        .result_metadata
        .as_ref()
        .ok_or_else(|| io::Error::other("shared build result is unavailable"))?;
    let status = match metadata.get("status").and_then(serde_json::Value::as_str) {
        Some("built") => BuildStatus::Built,
        Some("already-valid") => BuildStatus::AlreadyValid,
        _ => return Err(io::Error::other("shared build result is invalid")),
    };
    let outputs = metadata
        .get("outputs")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| io::Error::other("shared build result is invalid"))?
        .iter()
        .map(|output| {
            let name = output
                .get("name")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| io::Error::other("shared build result is invalid"))?;
            let path = output
                .get("path")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| io::Error::other("shared build result is invalid"))?;
            Ok::<(Vec<u8>, Vec<u8>), io::Error>((
                name.as_bytes().to_vec(),
                path.as_bytes().to_vec(),
            ))
        })
        .collect::<io::Result<Vec<_>>>()?;
    crate::backend::BuildResult::new(
        status,
        outputs,
        crate::backend::OutputTrust::TrustedExecutor,
    )
    .map_err(|_| io::Error::other("shared build result is invalid"))
}

fn shared_build_error_message(error: &crate::persistence::SharedBuildError) -> &'static str {
    match error.failure() {
        crate::persistence::SharedBuildFailure::Quota => "shared build quota exceeded",
        crate::persistence::SharedBuildFailure::Conflict => "shared build identity conflicts",
        crate::persistence::SharedBuildFailure::Configuration
        | crate::persistence::SharedBuildFailure::Connection
        | crate::persistence::SharedBuildFailure::InvalidState
        | crate::persistence::SharedBuildFailure::Query
        | crate::persistence::SharedBuildFailure::Commit => "shared build state operation failed",
    }
}

fn release_error_message(error: &io::Error) -> &'static str {
    if error.to_string() == "gateway store retention failed" {
        "gateway store retention failed"
    } else {
        "store lease state operation failed"
    }
}

fn execution_failure_message(error: &io::Error) -> &'static str {
    match error.to_string().as_str() {
        "Nomad transfer setup timed out" => "Nomad transfer setup timed out",
        "Nomad output collection timed out" => "Nomad output collection timed out",
        "Nomad connection lifetime exceeded" => "Nomad connection lifetime exceeded",
        "Nomad WebSocket read failed" => "Nomad WebSocket read failed",
        "Nomad build transfer failed" => "Nomad build transfer failed",
        _ => "BuildDerivation execution failed",
    }
}

fn execution_error_reason(error: &io::Error) -> &'static str {
    match error.kind() {
        io::ErrorKind::TimedOut => "timeout",
        io::ErrorKind::InvalidData => "invalid-data",
        io::ErrorKind::InvalidInput => "invalid-input",
        io::ErrorKind::NotFound => "not-found",
        io::ErrorKind::PermissionDenied => "permission-denied",
        _ => "execution-failure",
    }
}

fn execution_timeout_phase(error: &io::Error) -> Option<&'static str> {
    if error.kind() != io::ErrorKind::TimedOut {
        return None;
    }
    match error.to_string().as_str() {
        "backend permit wait timed out" => Some("backend-capacity"),
        "Nomad job execution timed out" => Some("nomad-execution"),
        "Nomad transfer setup timed out" => Some("transfer-setup"),
        "Nomad output collection timed out" => Some("output-collection"),
        "shared BuildDerivation follower wait timed out" => Some("shared-build-follower"),
        _ => Some("unknown"),
    }
}

fn reject(output: &mut impl Write, rejection: &str, message: &str) -> io::Result<()> {
    tracing::debug!(
        event = "worker.response.boundary",
        channel = "gateway-error",
        phase = "start",
        outcome = "rejected",
        rejection
    );
    tracing::error!(
        event = "worker.operation.rejected",
        rejection,
        reason = message,
        "worker operation rejected"
    );
    let response =
        nix_worker_protocol::write_worker_error(output, message).and_then(|()| output.flush());
    tracing::debug!(event = "worker.response.boundary", channel = "gateway-error", phase = "complete", success = response.is_ok(), error_kind = ?response.as_ref().err().map(io::Error::kind));
    response
}

#[cfg(test)]
mod timeout_diagnostic_tests {
    use super::*;

    #[test]
    fn recovered_success_is_consumable_as_durable_result() {
        struct Outputs;
        impl crate::shared_build::recovery::SharedBuildOutputStore for Outputs {
            fn retain_outputs(
                &mut self,
                _: &dyn crate::persistence::DatabaseSource,
                _: &crate::persistence::SharedBuild,
                _: Duration,
            ) -> io::Result<()> {
                Ok(())
            }
            fn validate_outputs(&mut self, _: &crate::build::BuildRequest) -> io::Result<()> {
                Ok(())
            }
            fn contains_all(&mut self, _: &[String]) -> io::Result<bool> {
                Ok(true)
            }
            fn protect_hook_delivery(
                &mut self,
                _: &dyn crate::persistence::DatabaseSource,
                _: &crate::persistence::SharedBuild,
            ) -> io::Result<()> {
                Ok(())
            }
        }
        struct Backends;
        impl crate::shared_build::recovery::RecoveryBackend for Backends {
            fn capabilities(
                &self,
                _: &str,
            ) -> Option<(
                crate::backend::BackendKind,
                crate::backend::BackendCapabilities,
            )> {
                None
            }
            fn adopt(
                &mut self,
                _: &crate::persistence::SharedBuild,
            ) -> io::Result<crate::shared_build::recovery::AdoptedExecution> {
                panic!("registered outputs need no adoption")
            }
        }
        let fixture = telchar_test_support::postgres::PostgresFixture::start();
        crate::persistence::migrate(fixture.url()).unwrap();
        let derivation = b"/nix/store/11111111111111111111111111111111-recovered.drv";
        let output = b"/nix/store/22222222222222222222222222222222-recovered";
        let request: crate::build::BuildRequest = serde_json::from_value(serde_json::json!({
            "derivation_path": derivation.as_slice(), "expected_outputs": [[b"out".as_slice(), output.as_slice()]],
            "output_authorities": [{"name": b"out".as_slice(), "path": output.as_slice(), "hash_algorithm": [], "hash": []}],
            "input_sources": [], "system": "x86_64-linux", "required_system_features": [],
            "builder": b"/bin/sh".as_slice(), "arguments": [], "environment": [
                [b"builder".as_slice(), b"/bin/sh".as_slice()], [b"name".as_slice(), b"recovered".as_slice()],
                [b"out".as_slice(), output.as_slice()], [b"system".as_slice(), b"x86_64-linux".as_slice()]
            ]
        })).unwrap();
        request.validate_for_execution().unwrap();
        let kind = crate::backend::BackendKind::Local;
        let database = crate::persistence::Database::connect(fixture.url()).unwrap();
        crate::persistence::claim_shared_build_with_request(
            &database,
            std::str::from_utf8(derivation).unwrap(),
            &request.shared_build_digest(),
            "local",
            kind,
            kind.capabilities(),
            None,
            &[std::str::from_utf8(output).unwrap()],
            &request,
        )
        .unwrap();
        crate::shared_build::recovery::reconcile_active_shared_builds(
            &database,
            Duration::from_secs(60),
            &mut Outputs,
            &mut Backends,
        )
        .unwrap();
        let build = crate::persistence::read_shared_build(
            &database,
            std::str::from_utf8(derivation).unwrap(),
        )
        .unwrap()
        .unwrap();
        let result = durable_shared_build_result(&build).unwrap();
        assert_eq!(result.outputs(), request.expected_outputs());
        assert_eq!(result.status(), BuildStatus::Built);
    }

    #[test]
    fn preserves_bounded_nomad_failure_diagnostics() {
        for message in [
            "Nomad transfer setup timed out",
            "Nomad output collection timed out",
            "Nomad connection lifetime exceeded",
            "Nomad WebSocket read failed",
            "Nomad build transfer failed",
        ] {
            let error = io::Error::other(message);
            assert_eq!(execution_failure_message(&error), message);
        }
        assert_eq!(
            execution_failure_message(&io::Error::other("private backend detail")),
            "BuildDerivation execution failed"
        );
    }

    #[test]
    fn classifies_backend_capacity_timeout() {
        let error = io::Error::new(io::ErrorKind::TimedOut, "backend permit wait timed out");

        assert_eq!(execution_timeout_phase(&error), Some("backend-capacity"));
    }

    #[test]
    fn classifies_nomad_and_transfer_timeouts() {
        for (message, phase) in [
            ("Nomad job execution timed out", "nomad-execution"),
            ("Nomad transfer setup timed out", "transfer-setup"),
            ("Nomad output collection timed out", "output-collection"),
            (
                "shared BuildDerivation follower wait timed out",
                "shared-build-follower",
            ),
        ] {
            let error = io::Error::new(io::ErrorKind::TimedOut, message);

            assert_eq!(execution_timeout_phase(&error), Some(phase));
        }
    }
}

#[cfg(test)]
mod admission_closure_tests {
    use super::*;
    use crate::backend::retained_input_tests::{metadata, request};

    #[test]
    fn cached_normalization_fallthrough_reuses_first_closure_without_querying_again() {
        struct CountingClosure(usize);
        impl crate::store::closure::StoreClosureBackend for CountingClosure {
            fn input_closure(
                &mut self,
                _: &[Vec<u8>],
            ) -> io::Result<Vec<crate::store::closure::ClosurePath>> {
                self.0 += 1;
                Ok(metadata())
            }
        }
        let mut store = CountingClosure(0);
        let request = request();
        let initial = admission_input_closure(&mut store, request.input_sources(), None).unwrap();
        assert_eq!(store.0, 1);
        let reused =
            admission_input_closure(&mut store, request.input_sources(), Some(initial)).unwrap();
        assert_eq!(reused, metadata());
        assert_eq!(
            store.0, 1,
            "cache miss must not repeat normalization traversal"
        );
    }
}
