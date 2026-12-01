use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use super::builder::NodeResources;
use super::graph::BuildGraph;
use super::logs::{NodeLogs, prefix};
use super::node::{
    NodeContext, NodeIo, NodeLog, NodeOutcome, NodeSessionFatal, execute_admitted_node,
};
use super::output::SessionOutput;
use super::{dependency_failure_message, requester_disconnected, write_direct_store_response};
use crate::build::BuildRequest;

pub(super) struct GraphContext<'a> {
    pub resources: &'a NodeResources,
    pub database: &'a crate::persistence::Database,
    pub session_id: &'a str,
    pub audit_subject: &'a str,
    pub quota_subject: &'a str,
    pub output_retention: crate::service::deployment::OutputRetention,
    pub output_hook: Option<&'a crate::service::output_hook::OutputHook>,
    pub original_derivations: &'a crate::build::OriginalDerivations,
    pub retain_original_derivations: bool,
    pub output_substitution: crate::service::config::OutputSubstitution,
    pub publication_policy: crate::service::hook_delivery::PublicationPolicy,
    pub maximum_retained_input_bytes: u64,
    pub disk_reserve: crate::service::disk_reserve::DiskReserve,
    pub disk_probe: &'a dyn crate::service::disk_reserve::DiskReserveProbe,
    pub store_directory: &'a Path,
    pub scheduler: &'a crate::shared_build::scheduler::SharedBuildScheduler,
    pub scheduling_limits: crate::service::config::SchedulingLimits,
    pub speculative_dependents: bool,
    pub maximum_nodes: usize,
    pub disconnect_policy: crate::service::deployment::RunningDisconnectPolicy,
    pub request_id: &'a str,
    pub keep_going: bool,
    pub continue_after_failure: bool,
    pub build_mode: u64,
    pub version: nix_worker_protocol::WorkerVersion,
    pub with_results: bool,
    pub targets: &'a [Vec<u8>],
    pub prefix_logs: bool,
    pub request_started: std::time::Instant,
}

pub(super) struct GraphResult {
    pub outcomes: BTreeMap<Vec<u8>, (u64, String)>,
    pub realizations: BTreeMap<Vec<u8>, Vec<nix_worker_protocol::BuildOutput>>,
    pub completed_outputs: BTreeSet<String>,
    pub detached: bool,
    pub answered_early: bool,
    pub first_failure: Option<crate::backend::BuildFailure>,
}

fn relay_log(
    context: &GraphContext<'_>,
    output: &mut SessionOutput,
    path: &[u8],
    chunk: &[u8],
    detached: &AtomicBool,
    cancelled: &AtomicBool,
) -> io::Result<()> {
    if detached.load(Ordering::Acquire) {
        return Ok(());
    }
    let message = if context.prefix_logs {
        prefix(path, chunk)
    } else {
        chunk.to_vec()
    };
    match output.log(&message) {
        Ok(()) => Ok(()),
        Err(error) => {
            tracing::info!(
                event = "worker.build_derivation.requester_detached",
                phase = "response-write",
                error_kind = ?error.kind(),
                running_disconnect_policy = context.disconnect_policy.as_str(),
                "running graph detached from requester"
            );
            detached.store(true, Ordering::Release);
            if context.disconnect_policy
                == crate::service::deployment::RunningDisconnectPolicy::CancelRunning
            {
                cancelled.store(true, Ordering::Release);
                Err(error)
            } else {
                Ok(())
            }
        }
    }
}

struct Completion {
    build: BuildRequest,
    outcome: NodeOutcome,
    truncated: bool,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn execute_graph(
    context: GraphContext<'_>,
    audit: Option<&crate::service::audit::SessionAudit<'_>>,
    builds: Vec<BuildRequest>,
    valid: &BTreeSet<Vec<u8>>,
    graph_realizations: &BTreeMap<Vec<u8>, Vec<nix_worker_protocol::BuildOutput>>,
    graph_roots: &mut dyn crate::store::export::TemporaryRoots,
    output: &mut SessionOutput,
    cancellation_input: &mut std::os::unix::net::UnixStream,
    mut result: GraphResult,
) -> Result<GraphResult, NodeSessionFatal> {
    tracing::debug!(
        event = "worker.graph.started",
        request_id = context.request_id,
        session_id = context.session_id,
        node_count = builds.len(),
        target_count = context.targets.len(),
        capacity = context.maximum_nodes,
        speculative = context.speculative_dependents
    );
    let mut graph = BuildGraph::new(builds, valid);
    let registrations = graph
        .priorities()
        .iter()
        .map(|(path, priority)| {
            context.scheduler.register_request_node(
                context.request_id,
                std::str::from_utf8(path).map_err(io::Error::other)?,
                *priority,
            )
        })
        .collect::<io::Result<Vec<_>>>()?;
    let detached = AtomicBool::new(false);
    let cancelled = AtomicBool::new(false);
    let mut failed_outputs = BTreeSet::new();
    let mut backend_counts = BTreeMap::<String, usize>::new();
    let mut logs = BTreeMap::<Vec<u8>, Receiver<Vec<u8>>>::new();
    let mut audits = BTreeMap::new();
    let (sender, receiver) = mpsc::sync_channel::<Completion>(context.maximum_nodes);
    let mut stopped = false;
    let mut fatal = None;
    let mut last_speculation = None;
    graph.debug_readiness(context.request_id, context.maximum_nodes, stopped);
    std::thread::scope(|scope| {
        loop {
            for build in graph.dependency_failures(&mut failed_outputs) {
                result.outcomes.insert(
                    build.derivation_path().to_vec(),
                    (10, dependency_failure_message(&build)),
                );
                if let Some(audit) = audit {
                    audit
                        .build(vec![
                            String::from_utf8_lossy(build.derivation_path()).into_owned(),
                        ])
                        .completed("failed", Vec::new());
                }
            }
            let mut ready = Vec::new();
            while !stopped && graph.running() < context.maximum_nodes {
                let Some(build) = graph.next_ready() else {
                    break;
                };
                ready.push(build);
            }
            let mut speculative_inputs = BTreeMap::new();
            let mut speculation_reasons = BTreeMap::<&'static str, usize>::new();
            if context.speculative_dependents && !stopped && graph.running() < context.maximum_nodes
            {
                for (candidate, dependencies) in graph.speculative_candidates() {
                    if graph.running() >= context.maximum_nodes {
                        break;
                    }
                    let mut deferred_reason = "ready";
                    let prepared = (|| -> io::Result<Option<super::node::SpeculativeInputs>> {
                        let mut backend = None;
                        let mut required_node = None;
                        let mut prerequisites = Vec::new();
                        let mut paths = BTreeMap::new();
                        for dependency in dependencies {
                            let Some(build) = crate::persistence::read_shared_build(
                                context.database,
                                std::str::from_utf8(&dependency).map_err(io::Error::other)?,
                            )
                            .map_err(io::Error::other)?
                            else {
                                deferred_reason = "missing-prerequisite-record";
                                return Ok(None);
                            };
                            if build.state == crate::persistence::SharedBuildState::Succeeded {
                                continue;
                            }
                            if !matches!(
                                build.state,
                                crate::persistence::SharedBuildState::Collecting
                                    | crate::persistence::SharedBuildState::Provisional
                            ) || !matches!(
                                build.backend_kind,
                                crate::backend::BackendKind::StaticSsh
                                    | crate::backend::BackendKind::Nomad
                            ) {
                                deferred_reason = "prerequisite-not-collecting-on-remote";
                                return Ok(None);
                            }
                            if backend
                                .as_ref()
                                .is_some_and(|name| *name != build.backend_name)
                            {
                                deferred_reason = "different-backends";
                                return Ok(None);
                            }
                            backend = Some(build.backend_name);
                            let Some(attempt) = crate::persistence::read_shared_build_attempt(
                                context.database,
                                std::str::from_utf8(&dependency).map_err(io::Error::other)?,
                            )
                            .map_err(io::Error::other)?
                            else {
                                deferred_reason = "missing-prerequisite-attempt";
                                return Ok(None);
                            };
                            if build.backend_kind == crate::backend::BackendKind::Nomad {
                                let Some(node) =
                                    crate::persistence::read_attempt_producer_location(
                                        context.database,
                                        attempt.attempt_id,
                                    )?
                                else {
                                    deferred_reason = "producer-node-unknown";
                                    return Ok(None);
                                };
                                if required_node
                                    .as_ref()
                                    .is_some_and(|selected| selected != &node)
                                {
                                    deferred_reason = "different-producer-nodes";
                                    return Ok(None);
                                }
                                required_node = Some(node);
                            }
                            let Some(request) = build.build_request else {
                                deferred_reason = "missing-prerequisite-specification";
                                return Ok(None);
                            };
                            let Some(outputs) = context
                                .resources
                                .shared_builds
                                .worker_outputs(&request.shared_build_key(), attempt.attempt_id)
                            else {
                                deferred_reason = "worker-output-metadata-unavailable";
                                return Ok(None);
                            };
                            for path in outputs.iter() {
                                paths.insert(path.store_path.clone(), path.clone());
                            }
                            prerequisites.push(attempt.attempt_id);
                        }
                        let Some(backend) = backend else {
                            deferred_reason = "no-remote-prerequisite";
                            return Ok(None);
                        };
                        let Some(permit) = (if required_node.is_some() {
                            context
                                .resources
                                .backends
                                .reserve_shared_node(&backend, &candidate)?
                        } else {
                            context
                                .resources
                                .backends
                                .reserve_collecting_host(&backend, &candidate)?
                        }) else {
                            deferred_reason = "placement-capacity-unavailable";
                            return Ok(None);
                        };
                        Ok(Some(super::node::SpeculativeInputs {
                            permit: Some(permit),
                            required_node,
                            prerequisites,
                            paths: paths.into_values().collect(),
                        }))
                    })();
                    if tracing::enabled!(tracing::Level::DEBUG) {
                        *speculation_reasons.entry(deferred_reason).or_default() += 1;
                    }
                    match prepared {
                        Ok(Some(inputs)) => {
                            let path = candidate.derivation_path().to_vec();
                            if let Some(build) = graph.start_speculative(&path) {
                                speculative_inputs.insert(path, inputs);
                                ready.push(build);
                            }
                        }
                        Ok(None) => {}
                        Err(error) => {
                            fatal = Some(NodeSessionFatal::Io(error));
                            stopped = true;
                            break;
                        }
                    }
                }
            }
            if tracing::enabled!(tracing::Level::DEBUG)
                && last_speculation.as_ref() != Some(&speculation_reasons)
            {
                if !speculation_reasons.is_empty() {
                    tracing::debug!(event = "worker.graph.speculation", request_id = context.request_id, session_id = context.session_id, reasons = ?speculation_reasons);
                }
                last_speculation = Some(speculation_reasons);
            }
            let paths = ready
                .iter()
                .map(|build| {
                    std::str::from_utf8(build.derivation_path()).expect("admitted derivation path")
                })
                .collect::<Vec<_>>();
            let preparations = match context.scheduler.stage_ready_nodes(&paths) {
                Ok(preparations) => preparations,
                Err(error) => {
                    fatal = Some(NodeSessionFatal::Io(error));
                    cancelled.store(true, Ordering::Release);
                    break;
                }
            };
            for (mut build, preparation) in ready.into_iter().zip(preparations) {
                let path = build.derivation_path().to_vec();
                let speculative = speculative_inputs.remove(&path);
                if let Some(audit) = audit {
                    audits.insert(
                        path.clone(),
                        audit.build(vec![String::from_utf8_lossy(&path).into_owned()]),
                    );
                }
                let (log_sender, log_receiver) = mpsc::sync_channel(8);
                logs.insert(path, log_receiver);
                let sender = sender.clone();
                let context = &context;
                let detached = &detached;
                let cancelled = &cancelled;
                let backend_counts = backend_counts.clone();
                let span = tracing::Span::current();
                scope.spawn(move || {
                    let _entered = span.enter();
                    let mut logs = NodeLogs::new(log_sender);
                    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                        || -> io::Result<NodeOutcome> {
                            let mut query = context.resources.gateway_store.query();
                            let mut export = context.resources.gateway_store.export();
                            let mut closure = context.resources.gateway_store.closure();
                            let mut retention = context.resources.gateway_store.retention()?;
                            let mut substitution = context.resources.gateway_store.substitution();
                            let mut executor = context.resources.backends.executor(
                                context.database.clone(),
                                context.resources.shared_builds.clone(),
                            )?;
                            let system = build.system().as_bytes().to_vec();
                            Ok(execute_admitted_node(
                                NodeContext {
                                    speculative,
                                    store_query: &mut query,
                                    build_executor: &mut executor,
                                    store_export: export.as_mut(),
                                    store_closure: closure.as_mut(),
                                    store_retention: retention.as_mut(),
                                    store_substitution: substitution.as_mut(),
                                    database: context.database,
                                    session_id: context.session_id,
                                    audit_subject: context.audit_subject,
                                    quota_subject: context.quota_subject,
                                    output_retention: context.output_retention,
                                    output_hook: context.output_hook,
                                    original_derivation: context
                                        .original_derivations
                                        .get(build.derivation_path())
                                        .map(Vec::as_slice),
                                    retain_original_derivations: context
                                        .retain_original_derivations,
                                    output_substitution: context.output_substitution,
                                    publication_policy: context.publication_policy,
                                    maximum_retained_input_bytes: context
                                        .maximum_retained_input_bytes,
                                    disk_reserve: context.disk_reserve,
                                    disk_probe: context.disk_probe,
                                    store_directory: context.store_directory,
                                    shared_builds: &context.resources.shared_builds,
                                    shared_build_scheduler: context.scheduler,
                                    scheduling_limits: context.scheduling_limits,
                                    build_mode: context.build_mode,
                                    requested_system: &system,
                                    request_started: None,
                                    request_backend_counts: backend_counts,
                                    preparation: Some(preparation),
                                },
                                &mut build,
                                NodeIo {
                                    log: &mut |event| {
                                        logs.send(
                                            match event {
                                                NodeLog::Chunk(chunk) => chunk,
                                                NodeLog::Following => {
                                                    b"identical build already in progress\n"
                                                }
                                            },
                                            cancelled,
                                        )
                                    },
                                    cancelled: &mut || Ok(cancelled.load(Ordering::Acquire)),
                                    detached: &|| detached.load(Ordering::Acquire),
                                },
                            ))
                        },
                    ))
                    .unwrap_or_else(|_| Err(io::Error::other("admitted node execution panicked")))
                    .unwrap_or_else(|error| NodeOutcome::SessionFatal(NodeSessionFatal::Io(error)));
                    let _ = sender.send(Completion {
                        build,
                        outcome,
                        truncated: logs.finish(),
                    });
                });
            }
            if graph.running() == 0 {
                if !stopped && !graph.is_empty() {
                    graph.report_stall();
                    fatal = Some(NodeSessionFatal::Io(io::Error::other(
                        "stored build graph has no ready node",
                    )));
                }
                break;
            }
            if !detached.load(Ordering::Acquire) {
                match requester_disconnected(cancellation_input) {
                    Ok(true) => {
                        tracing::info!(
                            event = "worker.build_derivation.requester_detached",
                            phase = "request-read",
                            running_disconnect_policy = context.disconnect_policy.as_str(),
                            "running graph detached from requester"
                        );
                        detached.store(true, Ordering::Release);
                        if context.disconnect_policy
                            == crate::service::deployment::RunningDisconnectPolicy::CancelRunning
                        {
                            cancelled.store(true, Ordering::Release);
                            stopped = true;
                        }
                    }
                    Ok(false) => {}
                    Err(error) => {
                        fatal.get_or_insert(NodeSessionFatal::Io(error));
                        cancelled.store(true, Ordering::Release);
                        stopped = true;
                    }
                }
            }
            for (path, receiver) in &logs {
                for chunk in receiver.try_iter().take(8) {
                    if let Err(error) =
                        relay_log(&context, output, path, &chunk, &detached, &cancelled)
                    {
                        stopped = true;
                        fatal.get_or_insert(NodeSessionFatal::Io(error));
                    }
                }
            }
            let completion = match receiver.recv_timeout(Duration::from_millis(10)) {
                Ok(completion) => completion,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    fatal = Some(NodeSessionFatal::Io(io::Error::other(
                        "node completion channel closed",
                    )));
                    break;
                }
            };
            let path = completion.build.derivation_path().to_vec();
            if let Some(receiver) = logs.remove(&path) {
                for chunk in receiver.try_iter() {
                    if let Err(error) =
                        relay_log(&context, output, &path, &chunk, &detached, &cancelled)
                    {
                        stopped = true;
                        fatal.get_or_insert(NodeSessionFatal::Io(error));
                    }
                }
            }
            if completion.truncated
                && let Err(error) = relay_log(
                    &context,
                    output,
                    &path,
                    crate::shared_build::LIVE_LOG_TRUNCATION_MARKER,
                    &detached,
                    &cancelled,
                )
            {
                stopped = true;
                fatal.get_or_insert(NodeSessionFatal::Io(error));
            }
            graph.complete(path.clone());
            tracing::debug!(event = "worker.graph.node_completed", request_id = context.request_id, session_id = context.session_id, derivation_path = %String::from_utf8_lossy(&path), outcome = match &completion.outcome { NodeOutcome::Succeeded { .. } => "succeeded", NodeOutcome::Failed(_) => "build-failed", NodeOutcome::SessionFatal(_) => "gateway-error" });
            let audit = audits.remove(&path);
            let output_paths = completion
                .build
                .expected_outputs()
                .iter()
                .map(|(_, path)| path.clone())
                .collect::<Vec<_>>();
            match completion.outcome {
                NodeOutcome::Succeeded {
                    cached,
                    audit_status,
                } => {
                    for path in &output_paths {
                        if let Err(error) = graph_roots.retain(path) {
                            fatal.get_or_insert(NodeSessionFatal::Io(error));
                            stopped = true;
                        }
                    }
                    if let Some(audit) = audit {
                        audit.completed(
                            audit_status,
                            output_paths
                                .iter()
                                .map(|path| String::from_utf8_lossy(path).into_owned())
                                .collect(),
                        );
                    }
                    if let Some(realizations) = graph_realizations.get(&path) {
                        result
                            .realizations
                            .insert(path.clone(), realizations.clone());
                    }
                    result.completed_outputs.extend(
                        output_paths
                            .iter()
                            .map(|path| String::from_utf8_lossy(path).into_owned()),
                    );
                    result
                        .outcomes
                        .insert(path.clone(), (if cached { 2 } else { 0 }, String::new()));
                    match crate::persistence::read_shared_build(
                        context.database,
                        std::str::from_utf8(&path).unwrap(),
                    ) {
                        Ok(Some(build)) => {
                            *backend_counts.entry(build.backend_name).or_default() += 1
                        }
                        Ok(None) => {}
                        Err(error) => {
                            fatal.get_or_insert(NodeSessionFatal::Io(io::Error::other(
                                error.to_string(),
                            )));
                            stopped = true;
                        }
                    }
                }
                NodeOutcome::Failed(failure) => {
                    result.first_failure.get_or_insert_with(|| failure.clone());
                    if let Some(audit) = audit {
                        audit.completed("failed", Vec::new());
                    }
                    result
                        .outcomes
                        .insert(path.clone(), (failure.status, failure.message.clone()));
                    failed_outputs.extend(output_paths);
                    for dependent in graph.dependency_failures(&mut failed_outputs) {
                        result.outcomes.insert(
                            dependent.derivation_path().to_vec(),
                            (10, dependency_failure_message(&dependent)),
                        );
                    }
                    if !context.keep_going && !result.answered_early {
                        if !detached.load(Ordering::Acquire) {
                            tracing::debug!(
                                event = "worker.response.boundary",
                                request_id = context.request_id,
                                session_id = context.session_id,
                                channel = "direct-build-result",
                                phase = "start",
                                outcome = "build-failed",
                                reason = "early-failure",
                                status = failure.status
                            );
                            let response = if context.targets.len() == 1 {
                                if context.with_results {
                                    nix_worker_protocol::write_build_failure_response(
                                        output,
                                        context.version,
                                        Some(&context.targets[0]),
                                        failure.status,
                                        &failure.message,
                                    )
                                } else {
                                    nix_worker_protocol::write_worker_error(
                                        output,
                                        &failure.message,
                                    )
                                }
                            } else {
                                write_direct_store_response(
                                    output,
                                    context.version,
                                    context.with_results,
                                    context.targets,
                                    &result.outcomes,
                                    &result.realizations,
                                )
                            }
                            .and_then(|_| output.close());
                            tracing::debug!(event = "worker.response.boundary", request_id = context.request_id, session_id = context.session_id, channel = "direct-build-result", phase = "complete", reason = "early-failure", success = response.is_ok(), error_kind = ?response.as_ref().err().map(io::Error::kind));
                            if let Err(error) = response
                                && !matches!(
                                    error.kind(),
                                    io::ErrorKind::BrokenPipe
                                        | io::ErrorKind::ConnectionReset
                                        | io::ErrorKind::ConnectionAborted
                                        | io::ErrorKind::NotConnected
                                )
                            {
                                fatal.get_or_insert(NodeSessionFatal::Io(error));
                            }
                        }
                        result.answered_early = true;
                        crate::service::metrics::build_request_finished(
                            context.request_started.elapsed(),
                            "failed",
                            Some("nix-build"),
                        );
                        detached.store(true, Ordering::Release);
                        crate::service::metrics::direct_store_failure_response(
                            context.continue_after_failure,
                        );
                        if context.continue_after_failure {
                            tracing::info!(
                                event = "worker.direct_store.continued",
                                request_id = context.request_id,
                                failed_derivation = %String::from_utf8_lossy(&path),
                                "failed direct-store request continues detached"
                            );
                        }
                        if !context.continue_after_failure {
                            stopped = true;
                            if context.disconnect_policy == crate::service::deployment::RunningDisconnectPolicy::CancelRunning {
                                cancelled.store(true, Ordering::Release);
                            }
                        }
                    }
                }
                NodeOutcome::SessionFatal(error) => {
                    fatal.get_or_insert(error);
                    stopped = true;
                    if context.disconnect_policy
                        == crate::service::deployment::RunningDisconnectPolicy::CancelRunning
                    {
                        cancelled.store(true, Ordering::Release);
                    }
                }
            }
            graph.debug_readiness(context.request_id, context.maximum_nodes, stopped);
        }
    });
    drop(registrations);
    result.detached = detached.load(Ordering::Acquire);
    tracing::debug!(
        event = "worker.graph.completed",
        request_id = context.request_id,
        session_id = context.session_id,
        outcome_count = result.outcomes.len(),
        detached = result.detached,
        answered_early = result.answered_early,
        gateway_error = fatal.is_some()
    );
    if let Some(NodeSessionFatal::Io(error)) = &fatal {
        tracing::debug!(event = "worker.graph.error", request_id = context.request_id, session_id = context.session_id, error_kind = ?error.kind());
    }
    match fatal {
        Some(error) if !result.answered_early => Err(error),
        Some(_) | None => Ok(result),
    }
}
