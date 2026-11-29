//! Runs one authenticated Nix worker session from operation dispatch through durable build completion and cleanup.

use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use nix_worker_protocol::{
    ProtocolSessionLimits, WorkerInput, WorkerOperation, WorkerReader, WorkerTrust,
    write_query_valid_paths_response,
};

use crate::backend::{BuildBackend, BuildExecution, BuildStatus};
use crate::build::BuildRequest;
use crate::store::query::QueryValidPathsStore;

static BUILD_REQUEST_SEQUENCE: AtomicU64 = AtomicU64::new(0);
static DERIVATION_LEASE_SEQUENCE: AtomicU64 = AtomicU64::new(0);
static OUTPUT_LEASE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

mod builder;
mod input;
mod output;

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
    } = context;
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

    macro_rules! execute_admitted_build {
        ($admitted:expr, $request_started:expr, $build_mode:expr, $requested_system:expr, $build_audit:expr, $failure_target:expr, $structured_failure:expr, $collect:expr, $detached:expr, $write_success:expr $(,)?) => {{
            'execution: {
            let mut admitted = $admitted;
            let request_started = $request_started;
            let build_mode = $build_mode;
            let requested_system = $requested_system;
            let build_audit = $build_audit;
                let cached_build = crate::persistence::read_shared_build(database, std::str::from_utf8(admitted.derivation_path()).map_err(|_| io::Error::other("invalid derivation path"))?)
                    .map_err(|_| io::Error::other("cached build lookup failed"))?;
                let mut cached_input_roots = None;
                let mut cached_input_closure = None;
                if cached_build.is_some_and(|build| build.state == crate::persistence::SharedBuildState::Succeeded && build.request_digest != admitted.shared_build_digest()) {
                    let mut roots = store_export.temporary_roots()?;
                    for path in admitted.input_sources() {
                        roots.retain(path)?;
                    }
                    let closure = store_closure.input_closure(admitted.input_sources())?;
                    admitted.set_input_closure(closure.iter().map(|path| path.store_path.as_bytes().to_vec()).collect());
                    cached_input_closure = Some(closure);
                    cached_input_roots = Some(roots);
                }
                let cached = return_cached_outputs(
                    &admitted,
                    database,
                    store_query,
                    store_export,
                    store_retention,
                    output_retention.duration(),
                    audit_subject,
                    quota_subject,
                );
                let cached = match cached {
                    Ok(cached) => cached,
                    Err(error) => {
                        tracing::warn!(event = "worker.build.cache_rejected", derivation_path = %String::from_utf8_lossy(admitted.derivation_path()), diagnostic = %error, "cached build request rejected");
                        return reject(&mut output, "cached-build-rejected", "cached build metadata could not be validated");
                    }
                };
                if cached {
                    if let Some(build_audit) = build_audit.as_ref() {
                        build_audit.completed("already-valid", admitted.expected_outputs().iter()
                            .map(|(_, path)| String::from_utf8_lossy(path).into_owned()).collect());
                    }
                    if !$detached.get() {
                        crate::service::activity::run("respond", || $write_success(&mut output, negotiated.version, true, &admitted))?;
                    }
                    if !$collect {
                        crate::service::metrics::build_request_finished(
                            request_started.elapsed(), "succeeded", None,
                        );
                    }
                    tracing::info!(
                        event = "worker.build_derivation.cached",
                        output_count = admitted.expected_outputs().len(),
                        "cached BuildDerivation outputs returned"
                    );
                    break 'execution Ok(());
                }
                if let Err(error) = disk_reserve.admit_build(
                    disk_probe,
                    &store_directory,
                ) {
                    disk_reserve_rejected("build", disk_reserve, error);
                    return reject(
                        &mut output,
                        "gateway-disk-reserve",
                        disk_reserve_error(error),
                    );
                }
                let derivation_path = match std::str::from_utf8(admitted.derivation_path()) {
                    Ok(path) => path,
                    Err(_) => {
                        return reject(
                            &mut output,
                            "invalid-build-derivation",
                            "invalid BuildDerivation request",
                        );
                    }
                };
                database.wait_for_ownership()?;
                let request_id = build_request_id();
                if let Err(error) = crate::persistence::create_build_request(
                    database,
                    &request_id,
                    derivation_path,
                    admitted.system(),
                    audit_subject,
                    quota_subject,
                ) {
                    tracing::warn!(
                        event = "database.build_request.failed",
                        operation = "create",
                        failure_class = error.failure().as_str(),
                        "build request persistence failed"
                    );
                    return reject(
                        &mut output,
                        "build-request-state",
                        "build request state operation failed",
                    );
                }
                tracing::info!(
                    event = "database.build_request.created",
                    operation = "create",
                    "build request persisted"
                );
                let derivation_info =
                    match store_export.query_path_info(std::path::Path::new(derivation_path)) {
                        Ok(info) if info.nar_size > 0 => Some(info),
                        Ok(info) => {
                            tracing::error!(
                                event = "gateway.store_retention.failed",
                                operation = "query-derivation-path-info",
                                nar_size = info.nar_size,
                                "gateway store returned invalid derivation metadata"
                            );
                            return reject(
                                &mut output,
                                "gateway-store-retention",
                                "gateway store retention failed",
                            );
                        }
                        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                        result => {
                            tracing::error!(
                                event = "gateway.store_retention.failed",
                                operation = "query-derivation-path-info",
                                diagnostic = ?result,
                                "gateway store retention failed"
                            );
                            return reject(
                                &mut output,
                                "gateway-store-retention",
                                "gateway store retention failed",
                            );
                        }
                    };
                if let Some(derivation_info) = derivation_info {
                    let lease_id = derivation_lease_id();
                    let derivation_entries = [crate::store::retention::RetentionEntry::new(
                        lease_id.clone(),
                        derivation_path,
                    )];
                    let retained_derivation = match crate::service::activity::run("retain-derivation", || store_retention.retain(&derivation_entries)) {
                        Ok(retained) => {
                            retention_batch_event("retain", "derivation", 1, "succeeded", None);
                            retained
                        }
                        Err(_) => {
                            retention_batch_event(
                                "retain",
                                "derivation",
                                1,
                                "failed",
                                Some("helper"),
                            );
                            return reject(
                                &mut output,
                                "gateway-store-retention",
                                "gateway store retention failed",
                            );
                        }
                    };
                    if let Err(_error) = crate::persistence::create_request_retained_lease(
                        database,
                        &lease_id,
                        &request_id,
                        derivation_path,
                        crate::persistence::StoreLeasePurpose::Derivation,
                        derivation_info.nar_size,
                        maximum_retained_input_bytes,
                    ) {
                        if store_retention.rollback(&retained_derivation).is_err() {
                            retention_batch_event(
                                "rollback",
                                "derivation",
                                1,
                                "failed",
                                Some("rollback"),
                            );
                            return reject(
                                &mut output,
                                "gateway-store-retention",
                                "gateway store retention failed",
                            );
                        }
                        retention_batch_event("rollback", "derivation", 1, "succeeded", None);
                        return reject(
                            &mut output,
                            "store-lease-state",
                            "store lease state operation failed",
                        );
                    }
                }
                let closure = match crate::service::activity::run("input-closure", || admission_input_closure(store_closure, admitted.input_sources(), cached_input_closure.take())) {
                    Ok(closure) => closure,
                    Err(error) => {
                        let (path, path_kind) = crate::store::closure::failure_path(&error)
                            .map(|(path, kind)| (path, kind.as_str()))
                            .unwrap_or(("none", "none"));
                        tracing::error!(
                            event = "gateway.input_closure.failed",
                            phase = crate::store::closure::failure_phase(&error)
                                .map(crate::store::closure::ClosureFailurePhase::as_str)
                                .unwrap_or("unknown"),
                            path,
                            path_kind,
                            "input closure query failed"
                        );
                        if let Err(error) = release_unattached_request_leases(
                            store_retention,
                            database,
                            &request_id,
                        ) {
                            return reject(
                                &mut output,
                                "request-lease-release",
                                release_error_message(&error),
                            );
                        }
                        return reject(
                            &mut output,
                            "input-closure-query",
                            "input closure query failed",
                        );
                    }
                };
                admitted.set_input_closure(closure.iter().map(|path| path.store_path.as_bytes().to_vec()).collect());
                let input_leases = closure
                    .iter()
                    .enumerate()
                    .map(|(index, path)| {
                        (
                            format!("input-{request_id}-{index}"),
                            path.store_path.clone(),
                            path.nar_size,
                        )
                    })
                    .collect::<Vec<_>>();
                let input_entries = input_leases
                    .iter()
                    .map(|(lease_id, store_path, _)| {
                        crate::store::retention::RetentionEntry::new(lease_id, store_path)
                    })
                    .collect::<Vec<_>>();
                let retained_inputs = match crate::service::activity::run("retain-inputs", || store_retention.retain(&input_entries)) {
                    Ok(retained) => {
                        retention_batch_event(
                            "retain",
                            "input",
                            input_entries.len(),
                            "succeeded",
                            None,
                        );
                        retained
                    }
                    Err(_) => {
                        retention_batch_event(
                            "retain",
                            "input",
                            input_entries.len(),
                            "failed",
                            Some("helper"),
                        );
                        if let Err(error) = release_unattached_request_leases(
                            store_retention,
                            database,
                            &request_id,
                        ) {
                            return reject(
                                &mut output,
                                "request-lease-release",
                                release_error_message(&error),
                            );
                        }
                        return reject(
                            &mut output,
                            "gateway-store-retention",
                            "gateway store retention failed",
                        );
                    }
                };
                if crate::persistence::create_request_input_leases_with_limit(
                    database,
                    &request_id,
                    maximum_retained_input_bytes,
                    &input_leases,
                )
                .is_err()
                {
                    if store_retention.rollback(&retained_inputs).is_err() {
                        retention_batch_event(
                            "rollback",
                            "input",
                            input_entries.len(),
                            "failed",
                            Some("rollback"),
                        );
                        return reject(
                            &mut output,
                            "gateway-store-retention",
                            "gateway store retention failed",
                        );
                    }
                    retention_batch_event(
                        "rollback",
                        "input",
                        input_entries.len(),
                        "succeeded",
                        None,
                    );
                    if let Err(error) = release_unattached_request_leases(
                        store_retention,
                        database,
                        &request_id,
                    ) {
                        return reject(
                            &mut output,
                            "request-lease-release",
                            release_error_message(&error),
                        );
                    }
                    return reject(
                        &mut output,
                        "store-lease-state",
                        "store lease state operation failed",
                    );
                }
                if let Err(error) =
                    crate::persistence::attach_request(database, session_id, &request_id)
                {
                    tracing::warn!(
                        event = "database.request_attachment.failed",
                        operation = "attach",
                        failure_class = error.failure().as_str(),
                        "request attachment persistence failed"
                    );
                    if let Err(error) = release_unattached_request_leases(
                        store_retention,
                        database,
                        &request_id,
                    ) {
                        return reject(
                            &mut output,
                            "request-lease-release",
                            release_error_message(&error),
                        );
                    }
                    return reject(
                        &mut output,
                        "request-attachment-state",
                        "request attachment state operation failed",
                    );
                }
                tracing::info!(
                    event = "database.request_attachment.attached",
                    operation = "attach",
                    state = "attached",
                    "request attachment persisted"
                );
                crate::service::metrics::build_admitted(
                    if build_mode == 0 {
                        "normal"
                    } else {
                        "unsupported"
                    },
                    admitted
                        .output_authorities()
                        .iter()
                        .any(|authority| !authority.hash_algorithm().is_empty()),
                    admitted.expected_outputs().len(),
                );
                tracing::info!(
                    event = "worker.build_derivation.admitted",
                    output_count = admitted.expected_outputs().len(),
                    input_count = admitted.input_sources().len(),
                    argument_count = admitted.arguments().len(),
                    environment_count = admitted.environment().len(),
                    requested_system,
                    build_mode,
                    "BuildDerivation request admitted"
                );
                let mut execution =
                    match BuildExecution::new(&request_id, &admitted, Duration::from_secs(60 * 60))
                    {
                        Ok(execution) => execution,
                        Err(error) => {
                            if let Err(release_error) = release_attached_request_leases(
                                store_retention,
                                database,
                                session_id,
                                &request_id,
                            ) {
                                return reject(
                                    &mut output,
                                    "request-lease-release",
                                    release_error_message(&release_error),
                                );
                            }
                            return Err(error);
                        }
                    };
                execution.set_input_closure(closure)?;
                drop(cached_input_roots);
                execution.set_trace_context(telchar_telemetry::TraceContext::capture_current());
                let requester_detached = std::cell::Cell::new($detached.get());
                let durable_execution_owned = std::cell::Cell::new(false);
                let mut completion_owner = None;
                let shared_build_key = admitted.shared_build_key();
                let derivation_path =
                    std::str::from_utf8(admitted.derivation_path()).map_err(|_| {
                        io::Error::new(io::ErrorKind::InvalidData, "invalid derivation path")
                    })?;
                let expected_outputs = admitted
                    .expected_outputs()
                    .iter()
                    .map(|(_, path)| {
                        std::str::from_utf8(path).map_err(|_| {
                            io::Error::new(io::ErrorKind::InvalidData, "invalid output path")
                        })
                    })
                    .collect::<io::Result<Vec<_>>>()?;
                tracing::debug!(event = "server.build.paths", derivation_path, outputs = ?expected_outputs);
                let required_features = admitted
                    .required_system_features()
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>();
                let selected_target =
                    build_executor.selected_target(admitted.system(), &required_features)?;
                execution.set_target_name(selected_target.name())?;
                let backend_execution_id =
                    build_executor.execution_id(&selected_target, shared_build_key.as_bytes())?;
                let shared_result = match shared_builds.acquire(&shared_build_key) {
                    crate::shared_build::SharedBuildAccess::Leader(leader) => {
                        crate::service::metrics::shared_build_leader();
                        tracing::info!(
                            event = "shared_build.coalescing.leader",
                            backend_name = selected_target.name(),
                            backend_kind = selected_target.kind().as_str(),
                            "request became shared-build leader"
                        );
                        let execution_started = std::time::Instant::now();
                        database.wait_for_ownership()?;
                        let durable_claim = crate::persistence::claim_shared_build_with_request(
                            database,
                            derivation_path,
                            &admitted.shared_build_digest(),
                            selected_target.name(),
                            selected_target.kind(),
                            selected_target.capabilities(),
                            backend_execution_id.as_deref(),
                            &expected_outputs,
                            &admitted,
                        );
                        let durable_claim = match durable_claim {
                            Ok(claim) => claim,
                            Err(error) => {
                                let _ = leader.complete(Err(
                                    crate::shared_build::SharedBuildTerminalFailure::Internal,
                                ));
                                return reject(
                                    &mut output,
                                    "shared-build-state",
                                    &format!("shared build claim failed: {:?}", error.failure()),
                                );
                            }
                        };
                        if durable_claim.ownership
                            == crate::persistence::SharedBuildOwnership::Joined
                        {
                            match durable_claim.build.state {
                                crate::persistence::SharedBuildState::Succeeded => {
                                    crate::service::metrics::shared_build_reused_result();
                                    tracing::info!(
                                        event = "shared_build.result.reused",
                                        backend_name = selected_target.name(),
                                        backend_kind = selected_target.kind().as_str(),
                                        "durable shared-build result reused"
                                    );
                                    match durable_shared_build_result(&durable_claim.build) {
                                        Ok(result) => leader.complete(Ok(result)).map_err(|_| {
                                            io::Error::other(
                                                "shared BuildDerivation execution failed",
                                            )
                                        }),
                                        Err(_) => {
                                            let _ = leader.complete(Err(
                                                crate::shared_build::SharedBuildTerminalFailure::Internal,
                                            ));
                                            return reject(
                                                &mut output,
                                                "shared-build-state",
                                                "shared build succeeded with invalid result metadata",
                                            );
                                        }
                                    }
                                }
                                crate::persistence::SharedBuildState::Failed => {
                                    match durable_shared_build_result(&durable_claim.build) {
                                        Ok(result) => leader.complete(Ok(result)).map_err(|_| io::Error::other("shared BuildDerivation execution failed")),
                                        Err(error) => {
                                            let _ = leader.complete(Err(crate::shared_build::SharedBuildTerminalFailure::Backend));
                                            Err(error)
                                        }
                                    }
                                }
                                crate::persistence::SharedBuildState::Claimed
                                | crate::persistence::SharedBuildState::Running
                                | crate::persistence::SharedBuildState::Collecting => {
                                    let result = match wait_for_shared_build_terminal_state(
                                        database,
                                        derivation_path,
                                        execution.timeout(),
                                    )
                                    .map_err(|error| {
                                        io::Error::new(
                                            error.kind(),
                                            format!("shared build terminal wait failed: {error}"),
                                        )
                                    })
                                    .and_then(|_| {
                                        crate::persistence::read_shared_build(
                                            database,
                                            derivation_path,
                                        )
                                        .map_err(|error| {
                                            io::Error::other(format!(
                                                "shared build read failed: {:?}",
                                                error.failure()
                                            ))
                                        })?
                                        .ok_or_else(|| io::Error::other("shared build is missing"))
                                    })
                                    .and_then(|build| durable_shared_build_result(&build))
                                    {
                                        Ok(result) => result,
                                        Err(error) => {
                                            let _ = leader.complete(Err(
                                                crate::shared_build::SharedBuildTerminalFailure::Internal,
                                            ));
                                            return reject(
                                                &mut output,
                                                "shared-build-state",
                                                &error.to_string(),
                                            );
                                        }
                                    };
                                    leader.complete(Ok(result)).map_err(|_| {
                                        io::Error::other("shared BuildDerivation execution failed")
                                    })
                                }
                            }
                        } else {
                            durable_execution_owned.set(true);
                            let queue_started = std::time::Instant::now();
                            crate::service::metrics::shared_build_enqueued();
                            tracing::info!(
                                event = "shared_build.queue.enqueued",
                                backend_name = selected_target.name(),
                                backend_kind = selected_target.kind().as_str(),
                                "shared build enqueued"
                            );
                            if let Err(error) = crate::persistence::enqueue_shared_build(
                                database,
                                derivation_path,
                                quota_subject,
                                scheduling_limits.maximum_queued_builds(),
                            )
                            .map_err(|error| {
                                tracing::warn!(
                                    event = "shared_build.scheduling.operation_failed",
                                    operation = "enqueue",
                                    failure = ?error.failure(),
                                    "shared build scheduling operation failed"
                                );
                                io::Error::other(shared_build_error_message(&error))
                            })
                            .and_then(|_| {
                                shared_build_scheduler.capacity_changed();
                                crate::service::activity::run("queue", || shared_build_scheduler
                                    .wait_for_admission(derivation_path))
                                    .map_err(|error| {
                                        tracing::warn!(
                                            event = "shared_build.scheduling.operation_failed",
                                            operation = "admission-wait",
                                            diagnostic = %error,
                                            "shared build scheduling operation failed"
                                        );
                                        error
                                    })
                            }) {
                                tracing::warn!(
                                    event = "shared_build.scheduling.failed",
                                    diagnostic = %error,
                                    "shared build scheduling failed"
                                );
                                crate::service::metrics::shared_build_left_queue();
                                let _ = crate::persistence::complete_shared_build_failure(
                                    database,
                                    derivation_path,
                                    "scheduling-failure",
                                    &serde_json::json!({"failure": execution_error_reason(&error)}),
                                    output_retention.duration(),
                                );
                                shared_build_scheduler.capacity_changed();
                                let _ = leader.complete(Err(
                                    crate::shared_build::SharedBuildTerminalFailure::Internal,
                                ));
                                return reject(
                                    &mut output,
                                    "shared-build-scheduling",
                                    "shared build scheduling failed",
                                );
                            }
                            crate::service::metrics::shared_build_admitted(queue_started.elapsed());
                            tracing::info!(
                                event = "shared_build.queue.admitted",
                                backend_name = selected_target.name(),
                                backend_kind = selected_target.kind().as_str(),
                                duration_ms = queue_started.elapsed().as_millis(),
                                "shared build left queue for execution"
                            );
                            let substitution_started = std::time::Instant::now();
                            let result = match crate::service::activity::run("substitute", || Ok(substitute_build_outputs(
                                store_substitution,
                                admitted.expected_outputs(),
                            )))? {
                                Some(result) => {
                                    crate::service::metrics::cache_substitution_finished(
                                        substitution_started.elapsed(),
                                        "hit",
                                    );
                                    tracing::info!(
                                        event = "worker.build_derivation.substituted",
                                        output_count = result.outputs().len(),
                                        "BuildDerivation outputs substituted through gateway store"
                                    );
                                    Ok(result)
                                }
                                None => {
                                    crate::service::metrics::cache_substitution_finished(
                                        substitution_started.elapsed(),
                                        "miss",
                                    );
                                    // Every failure from here, a backend permit timeout included,
                                    // must reach the shared-build failure handling below. An early
                                    // return would leave the shared build unfinished, and later
                                    // requests for the derivation would wait on it until they time out.
                                    (|| -> io::Result<_> {
                                    execution.set_producers(crate::persistence::read_output_producers(
                                        database, execution.input_closure().ok_or_else(|| io::Error::other("retained input closure is unavailable"))?,
                                    )?);
                                    let permit = build_executor
                                        .reserve_build(&execution, &required_features)?
                                        .ok_or_else(|| io::Error::other(
                                            "backend capacity reservation is unavailable",
                                        ))?;
                                    let selected_target = permit.target().clone();
                                    execution.set_target_name(selected_target.name())?;
                                    let backend_execution_id = build_executor.execution_id(
                                        &selected_target,
                                        shared_build_key.as_bytes(),
                                    )?;
                                    crate::persistence::reassign_running_shared_build(
                                        database,
                                        derivation_path,
                                        selected_target.name(),
                                        selected_target.kind(),
                                        selected_target.capabilities(),
                                        backend_execution_id.as_deref(),
                                    )
                                    .map_err(|error| io::Error::other(format!(
                                        "shared build backend assignment failed: {:?}",
                                        error.failure(),
                                    )))?;
                                    tracing::info!(
                                        event = "shared_build.backend.assigned",
                                        backend_name = selected_target.name(),
                                        backend_kind = selected_target.kind().as_str(),
                                        selection_priority = selected_target.selection_priority(),
                                        "shared build assigned available backend capacity"
                                    );
                                    crate::service::activity::run("execute", || build_executor.execute_reserved(
                            &execution,
                            permit,
                            &mut |chunk| {
                                if selected_target.kind() != crate::backend::BackendKind::Nomad {
                                    tracing::debug!(event = "server.build.output", output = %String::from_utf8_lossy(chunk));
                                }
                                if requester_detached.get() {
                                    return Ok(());
                                }
                                match output.log(chunk)
                                {
                                    Ok(()) => Ok(()),
                                    Err(_error)
                                        if running_disconnect_policy
                                            == crate::service::deployment::RunningDisconnectPolicy::DetachAndFinish =>
                                    {
                                        requester_detached.set(true);
                                        tracing::info!(
                                            event = "worker.build_derivation.requester_detached",
                                            phase = "response-write",
                                            error_kind = ?_error.kind(),
                                            running_disconnect_policy = running_disconnect_policy.as_str(),
                                            "running build detached from requester"
                                        );
                                        Ok(())
                                    }
                                    Err(error) => Err(error),
                                }
                            },
                            &mut || {
                                let disconnected = requester_disconnected(&mut cancellation_input)?;
                                if disconnected
                                    && running_disconnect_policy
                                        == crate::service::deployment::RunningDisconnectPolicy::DetachAndFinish
                                {
                                    if !requester_detached.replace(true) {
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
                        ))
                                    })()
                                }
                            };
                            match result {
                                Ok(result) => {
                                    if let Some(failure) = result.failure() {
                                        let build = crate::persistence::read_shared_build(database, derivation_path)
                                            .map_err(|_| io::Error::other("shared build read failed"))?;
                                        if !build.is_some_and(|build| build.state == crate::persistence::SharedBuildState::Failed) {
                                            crate::persistence::complete_shared_build_failure(
                                                database, derivation_path, "nix-build-failure",
                                                &serde_json::json!({"nix_failure": failure}), output_retention.duration(),
                                            ).map_err(|_| io::Error::other("shared build failure completion failed"))?;
                                        }
                                    }
                                    crate::service::metrics::build_execution_finished(
                                        execution_started.elapsed(),
                                        if result.failure().is_some() { "failed" } else { "succeeded" },
                                        None,
                                    );
                                    if result.failure().is_some() {
                                        leader.complete(Ok(result)).map_err(|_| io::Error::other("shared BuildDerivation execution failed"))
                                    } else {
                                        completion_owner = Some(leader);
                                        Ok(result)
                                    }
                                }
                                Err(error) => {
                                    crate::service::metrics::build_execution_finished(
                                        execution_started.elapsed(),
                                        "failed",
                                        Some(execution_error_reason(&error)),
                                    );
                                    let timeout_phase = execution_timeout_phase(&error);
                                    let _ = crate::persistence::complete_shared_build_failure(
                                        database,
                                        derivation_path,
                                        "backend-failure",
                                        &serde_json::json!({
                                            "reason": execution_error_reason(&error),
                                            "timeout_phase": timeout_phase,
                                        }),
                                        output_retention.duration(),
                                    );
                                    shared_build_scheduler.capacity_changed();
                                    let failure = if error.kind() == io::ErrorKind::Unsupported {
                                        crate::shared_build::SharedBuildTerminalFailure::BackendUnavailable
                                    } else {
                                        crate::shared_build::SharedBuildTerminalFailure::Backend
                                    };
                                    let _ = leader.complete(Err(failure));
                                    Err(error)
                                }
                            }
                        }
                    }
                    crate::shared_build::SharedBuildAccess::Follower(follower) => (|| {
                        if let Ok(Some(attempt)) = crate::persistence::read_shared_build_attempt(
                            database,
                            derivation_path,
                        ) {
                            attempt.trace_context.add_link(&tracing::Span::current());
                        }
                        let live_log_queue_bytes = build_executor.compatible_live_log_queue_bytes(
                            admitted.system(),
                            &required_features,
                        );
                        let mut live_logs = follower.subscribe_logs(live_log_queue_bytes);
                        crate::service::metrics::shared_build_follower();
                        tracing::info!(
                            event = "shared_build.coalescing.follower",
                            backend_name = selected_target.name(),
                            backend_kind = selected_target.kind().as_str(),
                            "request joined shared-build leader"
                        );
                        if !requester_detached.get() {
                            nix_worker_protocol::write_stderr_frame(
                                &mut output,
                                nix_worker_protocol::StderrFrame::Next {
                                    message: b"identical build already in progress\n".to_vec(),
                                },
                            )?;
                            output.flush()?;
                        }
                        let result = crate::service::activity::run("follow", || follower
                            .wait_timeout_with_logs(
                                execution.timeout(),
                                &mut live_logs,
                                &mut |chunk: &[u8]| -> io::Result<()> {
                                    if requester_detached.get() {
                                        return Ok(());
                                    }
                                    match output.log(chunk)
                                    {
                                        Ok(()) => Ok(()),
                                        Err(_error)
                                            if running_disconnect_policy
                                                == crate::service::deployment::RunningDisconnectPolicy::DetachAndFinish =>
                                        {
                                            requester_detached.set(true);
                                            tracing::info!(
                                                event = "worker.build_derivation.requester_detached",
                                                phase = "response-write",
                                                error_kind = ?_error.kind(),
                                                running_disconnect_policy = running_disconnect_policy.as_str(),
                                                "running build detached from requester"
                                            );
                                            Ok(())
                                        }
                                        Err(error) => Err(error),
                                    }
                                },
                            ))?
                            .ok_or_else(|| {
                                io::Error::new(
                                    io::ErrorKind::TimedOut,
                                    "shared BuildDerivation follower wait timed out",
                                )
                            })?
                            .map_err(|failure| {
                                match failure {
                            crate::shared_build::SharedBuildTerminalFailure::BackendUnavailable => {
                                io::Error::new(
                                    io::ErrorKind::Unsupported,
                                    "shared BuildDerivation execution is unavailable",
                                )
                            }
                                crate::shared_build::SharedBuildTerminalFailure::Backend
                                | crate::shared_build::SharedBuildTerminalFailure::Internal => {
                                    io::Error::other("shared BuildDerivation execution failed")
                                }
                            }
                            })?;
                        // Ordinary failure is durably terminal before registry completion.
                        // Do not wait on a newer retry that may already replace that row.
                        if result.failure().is_none() {
                            wait_for_shared_build_terminal(database, derivation_path)?;
                        }
                        Ok(result)
                    })()
                };
                let mut result = match shared_result {
                    Ok(result) => result,
                    Err(error) => {
                        let unavailable = error.kind() == io::ErrorKind::Unsupported;
                        if !$collect {
                            crate::service::metrics::build_request_finished(
                                request_started.elapsed(),
                                "failed",
                                Some(if unavailable {
                                    "unavailable"
                                } else {
                                    execution_error_reason(&error)
                                }),
                            );
                        }
                        tracing::error!(
                            event = if unavailable {
                                "worker.build_derivation.execution_unavailable"
                            } else {
                                "worker.build_derivation.failed"
                            },
                            reason = execution_error_reason(&error),
                            timeout_phase = execution_timeout_phase(&error),
                            "BuildDerivation execution failed"
                        );
                        if let Err(release_error) = release_attached_request_leases(
                            store_retention,
                            database,
                            session_id,
                            &request_id,
                        ) {
                            return reject(
                                &mut output,
                                "request-lease-release",
                                release_error_message(&release_error),
                            );
                        }
                        if requester_detached.get()
                            || error.kind() == io::ErrorKind::ConnectionAborted
                        {
                            return Ok(());
                        }
                        return reject(
                            &mut output,
                            if unavailable {
                                "execution-unavailable"
                            } else {
                                "build-derivation-failed"
                            },
                            if unavailable {
                                "BuildDerivation execution is unavailable"
                            } else {
                                execution_failure_message(&error)
                            },
                        );
                    }
                };
                if let Some(failure) = result.failure() {
                    if let Err(error) = release_attached_request_leases(store_retention, database, session_id, &request_id) {
                        return reject(&mut output, "request-lease-release", release_error_message(&error));
                    }
                    if let Some(build_audit) = build_audit.as_ref() { build_audit.completed("failed", Vec::new()); }
                    $detached.set($detached.get() || requester_detached.get());
                    if !$collect && !requester_detached.get() {
                        if $structured_failure {
                            nix_worker_protocol::write_build_failure_response(
                                &mut output, negotiated.version, $failure_target, failure.status, &failure.message,
                            )?;
                        } else {
                            nix_worker_protocol::write_worker_error(&mut output, &failure.message)?;
                            output.flush()?;
                        }
                    }
                    if !$collect {
                        crate::service::metrics::build_request_finished(request_started.elapsed(), "failed", Some("nix-build"));
                    }
                    break 'execution Err(failure.clone());
                }
                let validation_started = std::time::Instant::now();
                let output_paths = if result.gateway_validated() {
                    result.outputs().iter().map(|(_, path)| String::from_utf8(path.clone()).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid validated output path"))).collect::<io::Result<Vec<_>>>()
                } else {
                    crate::service::activity::run("validate-outputs", || validate_build_outputs(&result, &admitted, store_export))
                };
                crate::service::metrics::store_validation_finished(
                    validation_started.elapsed(),
                    if output_paths.is_ok() {
                        "succeeded"
                    } else {
                        "failed"
                    },
                    if admitted
                        .output_authorities()
                        .iter()
                        .any(|authority| !authority.hash_algorithm().is_empty())
                    {
                        "fixed_output"
                    } else {
                        "input_addressed"
                    },
                );
                let output_paths = match output_paths {
                    Ok(paths) => {
                        if durable_execution_owned.get() {
                            let build = crate::persistence::read_shared_build(
                                database,
                                derivation_path,
                            )
                            .map_err(|error| io::Error::other(shared_build_error_message(&error)))?
                            .ok_or_else(|| io::Error::other("shared build is missing"))?;
                            if build.state == crate::persistence::SharedBuildState::Running
                                && let Err(error) = crate::persistence::collect_shared_build(
                                    database,
                                    derivation_path,
                                )
                            {
                                return reject(
                                    &mut output,
                                    "shared-build-state",
                                    shared_build_error_message(&error),
                                );
                            }
                        }
                        paths
                    }
                    Err(error) => {
                        if durable_execution_owned.get() {
                            let _ = crate::persistence::complete_shared_build_failure(
                                database,
                                derivation_path,
                                "output-validation-failure",
                                &serde_json::json!({"reason": execution_error_reason(&error)}),
                                output_retention.duration(),
                            );
                            shared_build_scheduler.capacity_changed();
                        }
                        tracing::error!(
                            event = "worker.build_derivation.output_validation_failed",
                            reason = execution_error_reason(&error),
                            diagnostic = %error,
                            "BuildDerivation output validation failed"
                        );
                        if let Err(release_error) = release_attached_request_leases(
                            store_retention,
                            database,
                            session_id,
                            &request_id,
                        ) {
                            return reject(
                                &mut output,
                                "request-lease-release",
                                release_error_message(&release_error),
                            );
                        }
                        if requester_detached.get() {
                            return Ok(());
                        }
                        return reject(
                            &mut output,
                            "build-derivation-failed",
                            "BuildDerivation execution failed",
                        );
                    }
                };
                let output_leases = output_paths
                    .iter()
                    .map(|path| (output_lease_id(), path.clone()))
                    .collect::<Vec<_>>();
                let output_entries = output_leases
                    .iter()
                    .map(|(lease_id, store_path)| {
                        crate::store::retention::RetentionEntry::new(lease_id, store_path)
                    })
                    .collect::<Vec<_>>();
                let retained_outputs = match crate::service::activity::run("retain-outputs", || store_retention.retain(&output_entries)) {
                    Ok(retained) => {
                        retention_batch_event(
                            "retain",
                            "output",
                            output_entries.len(),
                            "succeeded",
                            None,
                        );
                        retained
                    }
                    Err(_) => {
                        retention_batch_event(
                            "retain",
                            "output",
                            output_entries.len(),
                            "failed",
                            Some("helper"),
                        );
                        if durable_execution_owned.get() {
                            crate::persistence::complete_shared_build_failure(
                                database, derivation_path, "output-retention-failure",
                                &serde_json::json!({"stage": "root"}), output_retention.duration(),
                            ).map_err(|failure| io::Error::other(shared_build_error_message(&failure)))?;
                            shared_build_scheduler.capacity_changed();
                        }
                        if let Err(release_error) = release_attached_request_leases(
                            store_retention,
                            database,
                            session_id,
                            &request_id,
                        ) {
                            return reject(
                                &mut output,
                                "request-lease-release",
                                release_error_message(&release_error),
                            );
                        }
                        return reject(
                            &mut output,
                            "gateway-store-retention",
                            "gateway store retention failed",
                        );
                    }
                };
                if crate::persistence::create_request_output_leases(
                    database,
                    &request_id,
                    output_retention.duration(),
                    &output_leases,
                )
                .is_err()
                {
                    if durable_execution_owned.get() {
                        let _ = crate::persistence::complete_shared_build_failure(
                            database,
                            derivation_path,
                            "output-retention-failure",
                            &serde_json::json!({"stage": "lease"}),
                            output_retention.duration(),
                        );
                        shared_build_scheduler.capacity_changed();
                    }
                    if store_retention.rollback(&retained_outputs).is_err() {
                        retention_batch_event(
                            "rollback",
                            "output",
                            output_entries.len(),
                            "failed",
                            Some("rollback"),
                        );
                        return reject(
                            &mut output,
                            "gateway-store-retention",
                            "gateway store retention failed",
                        );
                    }
                    retention_batch_event(
                        "rollback",
                        "output",
                        output_entries.len(),
                        "succeeded",
                        None,
                    );
                    if let Err(release_error) = release_attached_request_leases(
                        store_retention,
                        database,
                        session_id,
                        &request_id,
                    ) {
                        return reject(
                            &mut output,
                            "request-lease-release",
                            release_error_message(&release_error),
                        );
                    }
                    return reject(
                        &mut output,
                        "store-lease-state",
                        "store lease state operation failed",
                    );
                }
                if let Err(error) = release_attached_request_leases(
                    store_retention,
                    database,
                    session_id,
                    &request_id,
                ) {
                    if durable_execution_owned.get() {
                        crate::persistence::complete_shared_build_failure(
                            database, derivation_path, "request-release-failure",
                            &serde_json::json!({"stage": "completion-release"}), output_retention.duration(),
                        ).map_err(|failure| io::Error::other(shared_build_error_message(&failure)))?;
                        shared_build_scheduler.capacity_changed();
                    }
                    return reject(
                        &mut output,
                        "request-lease-release",
                        release_error_message(&error),
                    );
                }
                let build_already_succeeded =
                    crate::persistence::read_shared_build(database, derivation_path)
                        .ok()
                        .flatten()
                        .is_some_and(|build| {
                            build.state == crate::persistence::SharedBuildState::Succeeded
                        });
                if durable_execution_owned.get()
                    && !build_already_succeeded
                    && database.post_build_hooks_enabled()
                {
                    if let Err(error) = crate::service::hook_delivery::prepare_outputs(
                        database, derivation_path, store_retention, &output_paths,
                    ) {
                        crate::persistence::complete_shared_build_failure(
                            database, derivation_path, "hook_delivery-retention-failure",
                            &serde_json::json!({"stage": "hook_delivery-retention"}), output_retention.duration(),
                        ).map_err(|failure| io::Error::other(shared_build_error_message(&failure)))?;
                        return reject(&mut output, "gateway-store-retention", &error.to_string());
                    }
                }
                if durable_execution_owned.get()
                    && !build_already_succeeded
                    && let Err(error) = crate::persistence::complete_shared_build_success(
                        database,
                        derivation_path,
                        &serde_json::json!({
                        "status": match result.status() {
                            BuildStatus::Built => "built",
                            BuildStatus::AlreadyValid => "already-valid",
                            BuildStatus::Failed(_) => unreachable!("failure returned before output validation"),
                        },
                        "outputs": result.outputs().iter().map(|(name, path)| {
                            serde_json::json!({
                                "name": String::from_utf8_lossy(name),
                                "path": String::from_utf8_lossy(path),
                            })
                        }).collect::<Vec<_>>(),
                        }),
                        output_retention.duration(),
                    )
                {
                    return reject(
                        &mut output,
                        "shared-build-state",
                        &format!("shared build completion failed: {:?}", error.failure()),
                    );
                }
                if durable_execution_owned.get() {
                    shared_build_scheduler.capacity_changed();
                }
                if let Some(leader) = completion_owner.take() {
                    result.mark_gateway_validated();
                    leader.complete(Ok(result.clone())).map_err(|_| io::Error::other("shared BuildDerivation completion failed"))?;
                }
                if let Some(build_audit) = build_audit.as_ref() {
                    build_audit.completed("succeeded", admitted.expected_outputs().iter()
                        .map(|(_, path)| String::from_utf8_lossy(path).into_owned()).collect());
                }
                $detached.set($detached.get() || requester_detached.get());
                if !requester_detached.get() {
                    crate::service::activity::run("respond", || $write_success(
                        &mut output,
                        negotiated.version,
                        result.status() == BuildStatus::AlreadyValid,
                        &admitted,
                    ))?;
                }
                if !$collect {
                    crate::service::metrics::build_request_finished(
                        request_started.elapsed(),
                        "succeeded",
                        None,
                    );
                }
                tracing::info!(
                    event = "worker.build_derivation.completed",
                    output_count = result.outputs().len(),
                    status = ?result.status(),
                    "BuildDerivation execution completed"
                );
                Ok::<(), crate::backend::BuildFailure>(())
            }
        }};
    }

    'operations: loop {
        let receiving = tracing::enabled!(tracing::Level::TRACE).then(std::time::Instant::now);
        let operation = reader.read_operation();
        tracing::trace!(event = "worker.operation.received", operation = ?operation.as_ref().ok(), elapsed_us = receiving.map(|start| start.elapsed().as_micros() as u64), success = operation.is_ok());
        let _operation =
            tracing::info_span!("worker.operation", operation = ?operation.as_ref().ok()).entered();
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
                let _ = execute_admitted_build!(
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
                let request_detached = std::cell::Cell::new(false);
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
                let (admitted, graph_realizations) =
                    match crate::service::activity::run("load-derivation", || {
                        BuildRequest::load_stored_builds_with_realizations(
                            &derivation_paths,
                            store_export,
                            graph_roots.as_mut(),
                            backend_targets,
                            stored_build_limits,
                        )
                    }) {
                        Ok(admitted) => admitted,
                        Err(error) if error.kind() == io::ErrorKind::InvalidInput => {
                            return reject(
                                &mut output,
                                "unsupported-build-paths-with-results",
                                "unsupported BuildPathsWithResults request",
                            );
                        }
                        Err(error) => {
                            let dependency_result =
                                crate::build::stored_load_dependency_result(&error);
                            let dependency_target = dependency_result
                                .as_ref()
                                .map(|result| String::from_utf8_lossy(&result.target).into_owned())
                                .unwrap_or_else(|| "none".to_owned());
                            tracing::error!(
                                event = "gateway.stored_build.failed",
                                phase = crate::build::stored_load_failure_phase(&error)
                                    .map(crate::build::StoredLoadFailurePhase::as_str)
                                    .unwrap_or("unknown"),
                                dependency_phase =
                                    crate::build::stored_load_dependency_phase(&error)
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
                for build in &admitted {
                    for path in build
                        .input_sources()
                        .iter()
                        .chain(build.expected_outputs().iter().map(|(_, path)| path))
                    {
                        if graph_roots.retain(path).is_err() {
                            return reject(
                                &mut output,
                                "gateway-store-retention",
                                "gateway store retention failed",
                            );
                        }
                    }
                }
                let target = request.targets()[0].clone();
                let mut realizations = std::collections::BTreeMap::new();
                let mut first_failure = None;
                let mut answered_early = false;
                let mut failed_outputs = std::collections::BTreeSet::new();
                let mut builds = admitted.into_iter().peekable();
                while let Some(admitted) = builds.next() {
                    let terminal = builds.peek().is_none();
                    let requested_system = admitted.system().as_bytes().to_vec();
                    let dependency_audit = audit.map(|audit| {
                        audit.build(vec![
                            String::from_utf8_lossy(admitted.derivation_path()).into_owned(),
                        ])
                    });
                    let path = admitted.derivation_path().to_vec();
                    let build_outputs = graph_realizations
                        .get(admitted.derivation_path())
                        .cloned()
                        .unwrap_or_default();
                    let output_paths = admitted
                        .expected_outputs()
                        .iter()
                        .map(|(_, path)| path.clone())
                        .collect::<Vec<_>>();
                    if admitted
                        .input_sources()
                        .iter()
                        .any(|path| failed_outputs.contains(path))
                    {
                        outcomes.insert(path.clone(), (10, dependency_failure_message(&admitted)));
                        failed_outputs.extend(output_paths);
                        if let Some(audit) = dependency_audit.as_ref() {
                            audit.completed("failed", Vec::new());
                        }
                        continue;
                    }
                    let mut already_valid = false;
                    let succeeded = execute_admitted_build!(
                        admitted,
                        request_started,
                        request.build_mode(),
                        requested_system.as_slice(),
                        dependency_audit.as_ref(),
                        Some(target.as_slice()),
                        with_results,
                        true,
                        request_detached,
                        |output: &mut output::SessionOutput,
                         version,
                         cached,
                         _build: &BuildRequest| {
                            already_valid = cached;
                            if multiple {
                                return Ok::<_, io::Error>(());
                            }
                            if terminal && !with_results {
                                output
                                    .write_all(&nix_worker_protocol::STDERR_LAST.to_le_bytes())?;
                                output.write_all(&1_u64.to_le_bytes())?;
                                output.flush()?;
                            } else if terminal {
                                nix_worker_protocol::write_build_paths_with_results_response(
                                    output,
                                    version,
                                    [nix_worker_protocol::BuildPathResult {
                                        target: target.as_slice(),
                                        status: if cached { 2 } else { 0 },
                                        message: "",
                                        outputs: &select_direct_store_outputs(
                                            &target,
                                            &build_outputs,
                                        )?,
                                    }],
                                )?;
                            }
                            Ok::<_, io::Error>(())
                        },
                    );
                    match succeeded {
                        Ok(()) => {
                            realizations.insert(path.clone(), build_outputs.clone());
                            completed_outputs.extend(
                                output_paths
                                    .iter()
                                    .map(|path| String::from_utf8_lossy(path).into_owned()),
                            );
                            outcomes
                                .insert(path, (if already_valid { 2 } else { 0 }, String::new()));
                        }
                        Err(failure) => {
                            first_failure.get_or_insert_with(|| failure.clone());
                            outcomes.insert(path.clone(), (failure.status, failure.message));
                            failed_outputs.extend(output_paths);
                            if !keep_going && !answered_early {
                                let response = (|| -> io::Result<()> {
                                    if request_detached.get() {
                                        return Ok(());
                                    }
                                    if !multiple {
                                        let (status, message) = outcomes.get(&path).unwrap();
                                        if with_results {
                                            nix_worker_protocol::write_build_failure_response(
                                                &mut output,
                                                negotiated.version,
                                                Some(target.as_slice()),
                                                *status,
                                                message,
                                            )?;
                                        } else {
                                            nix_worker_protocol::write_worker_error(
                                                &mut output,
                                                message,
                                            )?;
                                        }
                                    } else {
                                        let mut response_outcomes = outcomes.clone();
                                        let mut response_failed_outputs = failed_outputs.clone();
                                        for pending in builds.clone().take(
                                            if request.targets().iter().any(|target| {
                                                target.split(|byte| *byte == b'!').next()
                                                    == Some(path.as_slice())
                                            }) {
                                                0
                                            } else {
                                                usize::MAX
                                            },
                                        ) {
                                            if pending
                                                .input_sources()
                                                .iter()
                                                .any(|path| response_failed_outputs.contains(path))
                                            {
                                                response_outcomes.insert(
                                                    pending.derivation_path().to_vec(),
                                                    (10, dependency_failure_message(&pending)),
                                                );
                                                response_failed_outputs.extend(
                                                    pending
                                                        .expected_outputs()
                                                        .iter()
                                                        .map(|(_, path)| path.clone()),
                                                );
                                                if request.targets().iter().any(|target| {
                                                    target.split(|byte| *byte == b'!').next()
                                                        == Some(pending.derivation_path())
                                                }) {
                                                    break;
                                                }
                                            }
                                        }
                                        write_direct_store_response(
                                            &mut output,
                                            negotiated.version,
                                            with_results,
                                            request.targets(),
                                            &response_outcomes,
                                            &realizations,
                                        )?;
                                    }
                                    output.close()
                                })();
                                if let Err(error) = response
                                    && (!continue_after_failure
                                        || !matches!(
                                            error.kind(),
                                            io::ErrorKind::BrokenPipe
                                                | io::ErrorKind::ConnectionReset
                                                | io::ErrorKind::ConnectionAborted
                                                | io::ErrorKind::NotConnected
                                        ))
                                {
                                    return Err(error);
                                }
                                answered_early = true;
                                request_detached.set(true);
                                crate::service::metrics::build_request_finished(
                                    request_started.elapsed(),
                                    "failed",
                                    Some("nix-build"),
                                );
                                crate::service::metrics::direct_store_failure_response(
                                    continue_after_failure,
                                );
                                if continue_after_failure {
                                    tracing::info!(event = "worker.direct_store.continued", request_id = direct_store_request_id, failed_derivation = %String::from_utf8_lossy(&path), remaining_nodes = builds.len(), "failed direct-store request continues detached");
                                }
                                if !continue_after_failure {
                                    break;
                                }
                            }
                        }
                    }
                }
                let failed = outcomes.values().any(|(status, _)| *status >= 3);
                if let Some(audit) = build_audit.as_ref() {
                    audit.completed(
                        if failed { "failed" } else { "succeeded" },
                        completed_outputs.into_iter().collect(),
                    );
                }
                if request_detached.get() {
                    if !answered_early {
                        crate::service::metrics::build_request_finished(
                            request_started.elapsed(),
                            if failed { "failed" } else { "succeeded" },
                            failed.then_some("nix-build"),
                        );
                    }
                    return Ok(());
                }
                if multiple {
                    write_direct_store_response(
                        &mut output,
                        negotiated.version,
                        with_results,
                        request.targets(),
                        &outcomes,
                        &realizations,
                    )?;
                } else if failed {
                    let failure = first_failure.as_ref().unwrap();
                    let (status, message) = (&failure.status, &failure.message);
                    if with_results {
                        nix_worker_protocol::write_build_failure_response(
                            &mut output,
                            negotiated.version,
                            Some(target.as_slice()),
                            *status,
                            message,
                        )?;
                    } else {
                        nix_worker_protocol::write_worker_error(&mut output, message)?;
                        output.flush()?;
                    }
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
                let info = match crate::store::export::query_path_info(path, store_export) {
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
                output.flush()?;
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
                let missing = match store_query.query_missing(request.targets()) {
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
fn return_cached_outputs(
    request: &BuildRequest,
    database: &crate::persistence::Database,
    store_query: &mut dyn QueryValidPathsStore,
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
        return Ok(false);
    };
    if build.state != crate::persistence::SharedBuildState::Succeeded {
        return Ok(false);
    }
    if build.request_digest != request.shared_build_digest()
        || build.build_request.as_ref() != Some(request)
    {
        tracing::warn!(
            event = "worker.build.cache_identity_mismatch",
            derivation_path,
            digest_matches = build.request_digest == request.shared_build_digest(),
            request_matches = build.build_request.as_ref() == Some(request),
            "cached build request identity mismatch"
        );
        return Err(io::Error::other("cached build request identity mismatch"));
    }
    let result = durable_shared_build_result(&build)?;
    if result.outputs() != request.expected_outputs() {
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
        store_retention.rollback(&retained)?;
        return Err(error);
    }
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
                outcomes
                    .get(path)
                    .map(|(status, message)| nix_worker_protocol::BuildPathResult {
                        target,
                        status: *status,
                        message,
                        outputs,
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
                | crate::persistence::SharedBuildState::Collecting => {}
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
            tracing::info!(
                event = "worker.build_derivation.substitution_missed",
                reason = execution_error_reason(&error),
                "BuildDerivation output substitution did not complete"
            );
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
    tracing::error!(
        event = "worker.operation.rejected",
        rejection,
        reason = message,
        "worker operation rejected"
    );
    nix_worker_protocol::write_worker_error(output, message)?;
    output.flush()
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
