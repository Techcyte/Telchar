//! Executes one admitted build through durable completion, without owning a client connection.

use std::io;
use std::path::Path;
use std::time::Duration;

use crate::backend::{BuildBackend, BuildExecution, BuildStatus};
use crate::build::BuildRequest;
use crate::store::query::QueryValidPathsStore;

use super::{
    admission_input_closure, build_request_id, derivation_lease_id, disk_reserve_error,
    disk_reserve_rejected, durable_shared_build_result, execution_error_reason,
    execution_failure_message, execution_timeout_phase, output_lease_id,
    release_attached_request_leases, release_error_message, release_unattached_request_leases,
    retention_batch_event, return_cached_outputs, shared_build_error_message,
    substitute_build_outputs, validate_build_outputs, wait_for_shared_build_terminal,
    wait_for_shared_build_terminal_state,
};

/// Live log events; the session adapter owns framing, bounds, and disconnect policy.
pub(super) enum NodeLog<'a> {
    Chunk(&'a [u8]),
    Following,
}

/// Callbacks supply log delivery and cancellation without granting client-output ownership.
/// The caller applies disconnect policy; a detached requester need not cancel execution.
pub(super) struct NodeIo<'a> {
    pub log: &'a mut dyn FnMut(NodeLog<'_>) -> io::Result<()>,
    pub cancelled: &'a mut dyn FnMut() -> io::Result<bool>,
    pub detached: &'a dyn Fn() -> bool,
}

pub(super) struct SpeculativeInputs {
    pub permit: Option<crate::backend::BackendPermit>,
    pub required_node: Option<String>,
    pub prerequisites: Vec<i64>,
    pub paths: Vec<crate::store::closure::ClosurePath>,
}

pub(super) struct NodeContext<'a, Q: QueryValidPathsStore + ?Sized> {
    pub speculative: Option<SpeculativeInputs>,
    pub store_query: &'a mut Q,
    pub build_executor: &'a mut dyn BuildBackend,
    pub store_export: &'a mut dyn crate::store::export::StoreExportBackend,
    pub store_closure: &'a mut dyn crate::store::closure::StoreClosureBackend,
    pub store_retention: &'a mut dyn crate::store::retention::StoreRetentionBackend,
    pub store_substitution: &'a mut dyn crate::store::substitution::StoreSubstitutionBackend,
    pub database: &'a crate::persistence::Database,
    pub session_id: &'a str,
    pub audit_subject: &'a str,
    pub quota_subject: &'a str,
    pub output_retention: crate::service::deployment::OutputRetention,
    pub output_hook: Option<&'a crate::service::output_hook::OutputHook>,
    pub original_derivation: Option<&'a [u8]>,
    pub retain_original_derivations: bool,
    pub output_substitution: crate::service::config::OutputSubstitution,
    pub publication_policy: crate::service::hook_delivery::PublicationPolicy,
    pub maximum_retained_input_bytes: u64,
    pub disk_reserve: crate::service::disk_reserve::DiskReserve,
    pub disk_probe: &'a dyn crate::service::disk_reserve::DiskReserveProbe,
    pub store_directory: &'a Path,
    pub shared_builds: &'a crate::shared_build::SharedBuildRegistry,
    pub shared_build_scheduler: &'a crate::shared_build::scheduler::SharedBuildScheduler,
    pub scheduling_limits: crate::service::config::SchedulingLimits,
    pub request_backend_counts: std::collections::BTreeMap<String, usize>,
    pub build_mode: u64,
    pub requested_system: &'a [u8],
    /// Only single-node requests record a request-level execution error here.
    pub request_started: Option<std::time::Instant>,
    pub preparation: Option<crate::shared_build::scheduler::ReadyNodePreparation<'a>>,
}

#[derive(Debug)]
pub(super) enum NodeOutcome {
    Succeeded {
        cached: bool,
        audit_status: &'static str,
    },
    Failed(crate::backend::BuildFailure),
    SessionFatal(NodeSessionFatal),
}

#[derive(Debug)]
pub(super) enum NodeSessionFatal {
    Reject {
        rejection: &'static str,
        message: String,
    },
    /// Unframed I/O errors propagate at the session boundary.
    Io(io::Error),
    /// Detached execution/validation errors terminate the session without a response.
    Detached,
}

impl NodeSessionFatal {
    fn reject(rejection: &'static str, message: &str) -> Self {
        tracing::debug!(event = "worker.build.rejection", rejection);
        Self::Reject {
            rejection,
            message: message.to_owned(),
        }
    }
}

impl From<io::Error> for NodeSessionFatal {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

fn check_cancelled(cancelled: &mut dyn FnMut() -> io::Result<bool>) -> io::Result<()> {
    if cancelled()? {
        Err(io::Error::new(
            io::ErrorKind::ConnectionAborted,
            "build cancelled",
        ))
    } else {
        Ok(())
    }
}

pub(super) fn execute_admitted_node<Q: QueryValidPathsStore + ?Sized>(
    context: NodeContext<'_, Q>,
    admitted: &mut BuildRequest,
    node_io: NodeIo<'_>,
) -> NodeOutcome {
    let _node = tracing::debug_span!(
        "build.node", session_id = context.session_id,
        derivation_path = %String::from_utf8_lossy(admitted.derivation_path()),
        request_id = tracing::field::Empty
    )
    .entered();
    tracing::debug!(event = "worker.build.node_started", session_id = context.session_id, derivation_path = %String::from_utf8_lossy(admitted.derivation_path()), input_count = admitted.input_sources().len(), output_count = admitted.expected_outputs().len(), speculative = context.speculative.is_some());
    let session_id = context.session_id;
    let policy = context.publication_policy;
    let database = context.database;
    let outcome = execute_node(
        context,
        admitted,
        NodeIo {
            log: node_io.log,
            cancelled: node_io.cancelled,
            detached: node_io.detached,
        },
    )
    .unwrap_or_else(NodeOutcome::SessionFatal);
    if let NodeOutcome::SessionFatal(NodeSessionFatal::Io(error)) = &outcome {
        tracing::debug!(event = "worker.build.node_error", session_id, derivation_path = %String::from_utf8_lossy(admitted.derivation_path()), error_kind = ?error.kind());
    }
    let outcome_name = match &outcome {
        NodeOutcome::Succeeded { .. } => "succeeded",
        NodeOutcome::Failed(_) => "build-failed",
        NodeOutcome::SessionFatal(NodeSessionFatal::Reject { .. }) => "rejected",
        NodeOutcome::SessionFatal(NodeSessionFatal::Io(_)) => "io-failed",
        NodeOutcome::SessionFatal(NodeSessionFatal::Detached) => "detached",
    };
    tracing::debug!(event = "worker.build.execution_outcome", session_id, derivation_path = %String::from_utf8_lossy(admitted.derivation_path()), outcome = outcome_name, publication_wait = policy.wait);
    if !policy.wait || !matches!(outcome, NodeOutcome::Succeeded { .. }) {
        tracing::debug!(event = "worker.build.publication_decision", session_id, derivation_path = %String::from_utf8_lossy(admitted.derivation_path()), reason = if policy.wait { "node-not-successful" } else { "wait-disabled" });
        return outcome;
    }
    let result = crate::service::hook_delivery::wait_for_publication(
        database,
        std::str::from_utf8(admitted.derivation_path()).expect("admitted derivation path"),
        policy.timeout,
        node_io.cancelled,
    );
    match result {
        Ok(()) => outcome,
        Err(error) if error.kind() == io::ErrorKind::ConnectionAborted => {
            NodeOutcome::SessionFatal(NodeSessionFatal::Detached)
        }
        Err(error) => {
            tracing::debug!(event = "worker.build.publication_decision", session_id, derivation_path = %String::from_utf8_lossy(admitted.derivation_path()), reason = "wait-failed", policy = ?policy.on_failure, error_kind = ?error.kind());
            crate::service::metrics::publication_wait_failed(policy.on_failure);
            match policy.on_failure {
                crate::service::hook_delivery::PublicationFailure::Warn => {
                    let message = format!("warning: {error}\n");
                    match (node_io.log)(NodeLog::Chunk(message.as_bytes())) {
                        Ok(()) => outcome,
                        Err(error) => NodeOutcome::SessionFatal(NodeSessionFatal::Io(error)),
                    }
                }
                crate::service::hook_delivery::PublicationFailure::Fail => {
                    NodeOutcome::Failed(crate::backend::BuildFailure {
                        status: 9,
                        message: error.to_string(),
                    })
                }
            }
        }
    }
}

fn capture_original_derivation(
    database: &crate::persistence::Database,
    admitted: &BuildRequest,
    enabled: bool,
    original: Option<&[u8]>,
) -> io::Result<()> {
    let derivation_path =
        std::str::from_utf8(admitted.derivation_path()).map_err(io::Error::other)?;
    if enabled {
        let captured = original.map(std::borrow::Cow::Borrowed).or_else(|| {
            use std::io::Read;
            let path = std::str::from_utf8(admitted.derivation_path()).ok()?;
            use std::os::unix::fs::OpenOptionsExt;
            let mut file = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32)
                .open(path)
                .ok()?;
            let metadata = file.metadata().ok()?;
            if !metadata.is_file() || metadata.len() > 16 * 1024 * 1024 {
                return None;
            }
            let mut bytes = Vec::new();
            file.by_ref()
                .take(16 * 1024 * 1024 + 1)
                .read_to_end(&mut bytes)
                .ok()?;
            (bytes.len() <= 16 * 1024 * 1024).then_some(std::borrow::Cow::Owned(bytes))
        });
        if let Some(bytes) = captured {
            if let Err(error) = crate::persistence::retain_original_derivation(
                database,
                derivation_path,
                &admitted.shared_build_digest(),
                &bytes,
            ) {
                tracing::warn!(event="history.original.unavailable", error_kind=?error.kind(), "original derivation capture unavailable");
                database.wait_for_ownership()?;
            }
        } else {
            tracing::debug!(
                event = "history.original.unavailable",
                reason = "not-local-or-bounded",
                "original derivation unavailable"
            );
        }
    }
    Ok(())
}

fn execute_node<Q: QueryValidPathsStore + ?Sized>(
    context: NodeContext<'_, Q>,
    admitted: &mut BuildRequest,
    node_io: NodeIo<'_>,
) -> Result<NodeOutcome, NodeSessionFatal> {
    let NodeContext {
        store_query,
        build_executor,
        store_export,
        store_closure,
        store_retention,
        store_substitution,
        database,
        session_id,
        audit_subject,
        quota_subject,
        output_retention,
        publication_policy: _,
        retain_original_derivations,
        original_derivation,
        output_substitution,
        output_hook,
        maximum_retained_input_bytes,
        disk_reserve,
        disk_probe,
        store_directory,
        shared_builds,
        shared_build_scheduler,
        scheduling_limits,
        request_backend_counts,
        build_mode,
        requested_system,
        request_started,
        mut preparation,
        mut speculative,
    } = context;
    let cached_build = crate::persistence::read_shared_build(
        database,
        std::str::from_utf8(admitted.derivation_path())
            .map_err(|_| io::Error::other("invalid derivation path"))?,
    )
    .map_err(|_| io::Error::other("cached build lookup failed"))?;
    let mut cached_input_roots = None;
    let mut cached_input_closure = None;
    if cached_build.is_some_and(|build| {
        build.state == crate::persistence::SharedBuildState::Succeeded
            && build.request_digest != admitted.shared_build_digest()
    }) {
        tracing::debug!(event = "worker.build.input_normalization", session_id, derivation_path = %String::from_utf8_lossy(admitted.derivation_path()), phase = "cache-lookup", reason = "persisted-digest-differs", digest = ?admitted.shared_build_digest(), input_count = admitted.input_sources().len());
        let mut roots = store_export.temporary_roots()?;
        for path in admitted.input_sources() {
            roots.retain(path)?;
        }
        let closure = store_closure.input_closure(admitted.input_sources())?;
        admitted.set_input_closure(
            closure
                .iter()
                .map(|path| path.store_path.as_bytes().to_vec())
                .collect(),
        );
        tracing::debug!(event = "worker.build.input_normalization", session_id, derivation_path = %String::from_utf8_lossy(admitted.derivation_path()), phase = "cache-lookup", reason = "closure-resolved", digest = ?admitted.shared_build_digest(), input_count = admitted.input_sources().len());
        cached_input_closure = Some(closure);
        cached_input_roots = Some(roots);
    }
    let cached = return_cached_outputs(
        admitted,
        session_id,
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
            tracing::warn!(event = "worker.build.cache_rejected", session_id, derivation_path = %String::from_utf8_lossy(admitted.derivation_path()), diagnostic = %error, "cached build request rejected");
            return Err(NodeSessionFatal::reject(
                "cached-build-rejected",
                "cached build metadata could not be validated",
            ));
        }
    };
    if cached {
        capture_original_derivation(
            database,
            admitted,
            retain_original_derivations,
            original_derivation,
        )?;
        tracing::info!(
            event = "worker.build_derivation.cached",
            output_count = admitted.expected_outputs().len(),
            "cached BuildDerivation outputs returned"
        );
        return Ok(NodeOutcome::Succeeded {
            cached: true,
            audit_status: "already-valid",
        });
    }
    if let Err(error) = disk_reserve.admit_build(disk_probe, store_directory) {
        disk_reserve_rejected("build", disk_reserve, error);
        return Err(NodeSessionFatal::reject(
            "gateway-disk-reserve",
            disk_reserve_error(error),
        ));
    }
    let derivation_path = match std::str::from_utf8(admitted.derivation_path()) {
        Ok(path) => path,
        Err(_) => {
            return Err(NodeSessionFatal::reject(
                "invalid-build-derivation",
                "invalid BuildDerivation request",
            ));
        }
    };
    database.wait_for_ownership()?;
    let request_id = build_request_id();
    tracing::Span::current().record("request_id", request_id.as_str());
    tracing::debug!(
        event = "worker.build.request_linked",
        session_id,
        request_id,
        derivation_path
    );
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
        return Err(NodeSessionFatal::reject(
            "build-request-state",
            "build request state operation failed",
        ));
    }
    tracing::info!(
        event = "database.build_request.created",
        operation = "create",
        "build request persisted"
    );
    let derivation_info = match store_export.query_path_info(std::path::Path::new(derivation_path))
    {
        Ok(info) if info.nar_size > 0 => Some(info),
        Ok(info) => {
            tracing::error!(
                event = "gateway.store_retention.failed",
                operation = "query-derivation-path-info",
                nar_size = info.nar_size,
                "gateway store returned invalid derivation metadata"
            );
            return Err(NodeSessionFatal::reject(
                "gateway-store-retention",
                "gateway store retention failed",
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        result => {
            tracing::error!(
                event = "gateway.store_retention.failed",
                operation = "query-derivation-path-info",
                diagnostic = ?result,
                "gateway store retention failed"
            );
            return Err(NodeSessionFatal::reject(
                "gateway-store-retention",
                "gateway store retention failed",
            ));
        }
    };
    if let Some(derivation_info) = derivation_info {
        let lease_id = derivation_lease_id();
        let derivation_entries = [crate::store::retention::RetentionEntry::new(
            lease_id.clone(),
            derivation_path,
        )];
        let retained_derivation = match crate::service::activity::run("retain-derivation", || {
            store_retention.retain(&derivation_entries)
        }) {
            Ok(retained) => {
                retention_batch_event("retain", "derivation", 1, "succeeded", None);
                retained
            }
            Err(_) => {
                retention_batch_event("retain", "derivation", 1, "failed", Some("helper"));
                return Err(NodeSessionFatal::reject(
                    "gateway-store-retention",
                    "gateway store retention failed",
                ));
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
                retention_batch_event("rollback", "derivation", 1, "failed", Some("rollback"));
                return Err(NodeSessionFatal::reject(
                    "gateway-store-retention",
                    "gateway store retention failed",
                ));
            }
            retention_batch_event("rollback", "derivation", 1, "succeeded", None);
            return Err(NodeSessionFatal::reject(
                "store-lease-state",
                "store lease state operation failed",
            ));
        }
    }
    if let Some(inputs) = &mut speculative {
        let metadata = inputs
            .paths
            .iter()
            .map(|path| (path.store_path.as_bytes().to_vec(), path.clone()))
            .collect::<std::collections::BTreeMap<_, _>>();
        let mut pending = admitted
            .input_sources()
            .iter()
            .filter(|path| metadata.contains_key(*path))
            .cloned()
            .collect::<std::collections::BTreeSet<_>>();
        let mut selected = std::collections::BTreeMap::new();
        while let Some(path) = pending.pop_first() {
            if selected.contains_key(&path) {
                continue;
            }
            let info = metadata
                .get(&path)
                .ok_or_else(|| io::Error::other("speculative input metadata is incomplete"))?;
            pending.extend(info.references.iter().map(|path| path.as_bytes().to_vec()));
            selected.insert(path, info.clone());
        }
        inputs.paths = selected.into_values().collect();
    }
    let local_paths = speculative
        .as_ref()
        .map(|inputs| {
            inputs
                .paths
                .iter()
                .map(|path| path.store_path.as_bytes().to_vec())
                .collect::<std::collections::BTreeSet<_>>()
        })
        .unwrap_or_default();
    let gateway_roots = admitted
        .input_sources()
        .iter()
        .filter(|path| !local_paths.contains(*path))
        .cloned()
        .collect::<Vec<_>>();
    let closure = match crate::service::activity::run("input-closure", || {
        let mut closure =
            admission_input_closure(store_closure, &gateway_roots, cached_input_closure.take())?;
        if let Some(inputs) = &speculative {
            let mut paths = closure
                .into_iter()
                .map(|path| (path.store_path.clone(), path))
                .collect::<std::collections::BTreeMap<_, _>>();
            for path in &inputs.paths {
                paths
                    .entry(path.store_path.clone())
                    .or_insert_with(|| path.clone());
            }
            closure = paths.into_values().collect();
        }
        crate::store::closure::validate_input_closure(admitted.input_sources(), &closure, false)?;
        Ok(closure)
    }) {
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
            if let Err(error) =
                release_unattached_request_leases(store_retention, database, &request_id)
            {
                return Err(NodeSessionFatal::reject(
                    "request-lease-release",
                    release_error_message(&error),
                ));
            }
            return Err(NodeSessionFatal::reject(
                "input-closure-query",
                "input closure query failed",
            ));
        }
    };
    tracing::debug!(event = "worker.build.input_normalization", session_id, derivation_path = %String::from_utf8_lossy(admitted.derivation_path()), phase = "admission", reason = "closure-resolved", root_count = admitted.input_sources().len(), closure_count = closure.len(), speculative = speculative.is_some());
    admitted.set_input_closure(
        closure
            .iter()
            .map(|path| path.store_path.as_bytes().to_vec())
            .collect(),
    );
    tracing::debug!(event = "worker.build.normalized_identity", session_id, request_id, derivation_path = %String::from_utf8_lossy(admitted.derivation_path()), digest = ?admitted.shared_build_digest(), input_count = admitted.input_sources().len());
    let input_leases = closure
        .iter()
        .filter(|path| !local_paths.contains(path.store_path.as_bytes()))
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
    let retained_inputs = match crate::service::activity::run("retain-inputs", || {
        store_retention.retain(&input_entries)
    }) {
        Ok(retained) => {
            retention_batch_event("retain", "input", input_entries.len(), "succeeded", None);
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
            if let Err(error) =
                release_unattached_request_leases(store_retention, database, &request_id)
            {
                return Err(NodeSessionFatal::reject(
                    "request-lease-release",
                    release_error_message(&error),
                ));
            }
            return Err(NodeSessionFatal::reject(
                "gateway-store-retention",
                "gateway store retention failed",
            ));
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
            return Err(NodeSessionFatal::reject(
                "gateway-store-retention",
                "gateway store retention failed",
            ));
        }
        retention_batch_event("rollback", "input", input_entries.len(), "succeeded", None);
        if let Err(error) =
            release_unattached_request_leases(store_retention, database, &request_id)
        {
            return Err(NodeSessionFatal::reject(
                "request-lease-release",
                release_error_message(&error),
            ));
        }
        return Err(NodeSessionFatal::reject(
            "store-lease-state",
            "store lease state operation failed",
        ));
    }
    if let Err(error) = crate::persistence::attach_request(database, session_id, &request_id) {
        tracing::warn!(
            event = "database.request_attachment.failed",
            operation = "attach",
            failure_class = error.failure().as_str(),
            "request attachment persistence failed"
        );
        if let Err(error) =
            release_unattached_request_leases(store_retention, database, &request_id)
        {
            return Err(NodeSessionFatal::reject(
                "request-lease-release",
                release_error_message(&error),
            ));
        }
        return Err(NodeSessionFatal::reject(
            "request-attachment-state",
            "request attachment state operation failed",
        ));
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
        match BuildExecution::new(&request_id, admitted, Duration::from_secs(60 * 60)) {
            Ok(execution) => execution,
            Err(error) => {
                if let Err(release_error) = release_attached_request_leases(
                    store_retention,
                    database,
                    session_id,
                    &request_id,
                ) {
                    return Err(NodeSessionFatal::reject(
                        "request-lease-release",
                        release_error_message(&release_error),
                    ));
                }
                return Err(error.into());
            }
        };
    execution.set_output_substitution(output_substitution);
    execution.set_request_backend_counts(request_backend_counts);
    execution.set_input_closure(closure)?;
    execution.set_store_local_inputs(local_paths);
    if let Some(node) = speculative
        .as_ref()
        .and_then(|inputs| inputs.required_node.as_deref())
    {
        execution.set_required_node(node)?;
    }
    drop(cached_input_roots);
    execution.set_trace_context(telchar_telemetry::TraceContext::capture_current());
    let durable_execution_owned = std::cell::Cell::new(false);
    let mut completion_owner = None;
    let shared_build_key = admitted.shared_build_key();
    let derivation_path = std::str::from_utf8(admitted.derivation_path())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid derivation path"))?;
    let expected_outputs = admitted
        .expected_outputs()
        .iter()
        .map(|(_, path)| {
            std::str::from_utf8(path)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid output path"))
        })
        .collect::<io::Result<Vec<_>>>()?;
    tracing::debug!(
        event = "server.build.paths",
        derivation_path,
        request_id,
        output_count = expected_outputs.len()
    );
    let required_features = admitted
        .required_system_features()
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    let selected_target = build_executor.selected_build_target(admitted, &required_features)?;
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
                admitted,
            );
            let durable_claim = match durable_claim {
                Ok(claim) => claim,
                Err(error) => {
                    let _ = leader.complete(Err(
                        crate::shared_build::SharedBuildTerminalFailure::Internal,
                    ));
                    return Err(NodeSessionFatal::reject(
                        "shared-build-state",
                        &format!("shared build claim failed: {:?}", error.failure()),
                    ));
                }
            };
            capture_original_derivation(
                database,
                admitted,
                retain_original_derivations,
                original_derivation,
            )?;
            if durable_claim.ownership == crate::persistence::SharedBuildOwnership::Joined {
                if let Some(inputs) = &mut speculative {
                    drop(inputs.permit.take());
                }
                drop(preparation.take());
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
                                io::Error::other("shared BuildDerivation execution failed")
                            }),
                            Err(_) => {
                                let _ = leader.complete(Err(
                                    crate::shared_build::SharedBuildTerminalFailure::Internal,
                                ));
                                return Err(NodeSessionFatal::reject(
                                    "shared-build-state",
                                    "shared build succeeded with invalid result metadata",
                                ));
                            }
                        }
                    }
                    crate::persistence::SharedBuildState::Failed => {
                        match durable_shared_build_result(&durable_claim.build) {
                            Ok(result) => leader.complete(Ok(result)).map_err(|_| {
                                io::Error::other("shared BuildDerivation execution failed")
                            }),
                            Err(error) => {
                                let _ = leader.complete(Err(
                                    crate::shared_build::SharedBuildTerminalFailure::Backend,
                                ));
                                Err(error)
                            }
                        }
                    }
                    crate::persistence::SharedBuildState::Claimed
                    | crate::persistence::SharedBuildState::Running
                    | crate::persistence::SharedBuildState::Collecting
                    | crate::persistence::SharedBuildState::Provisional => {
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
                            crate::persistence::read_shared_build(database, derivation_path)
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
                                return Err(NodeSessionFatal::reject(
                                    "shared-build-state",
                                    &error.to_string(),
                                ));
                            }
                        };
                        leader.complete(Ok(result)).map_err(|_| {
                            io::Error::other("shared BuildDerivation execution failed")
                        })
                    }
                }
            } else {
                durable_execution_owned.set(true);
                execution.set_producers(crate::persistence::read_output_producers(
                    database,
                    execution.input_closure().unwrap_or_default(),
                ).unwrap_or_else(|error| {
                    tracing::warn!(event = "shared_build.locality.unavailable", diagnostic = %error,
                        "producer locality unavailable; using ordinary scheduling");
                    Vec::new()
                }));
                let queue_affinity = shared_build_scheduler.register_producer_affinity(
                    derivation_path,
                    build_executor.producer_affinity_available(&execution),
                );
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
                    drop(preparation.take());
                    shared_build_scheduler.capacity_changed();
                    crate::service::activity::run("queue", || {
                        shared_build_scheduler.wait_for_admission_with_cancellation(
                            derivation_path,
                            node_io.cancelled,
                        )
                    })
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
                    release_attached_request_leases(
                        store_retention,
                        database,
                        session_id,
                        &request_id,
                    )
                    .map_err(|error| {
                        NodeSessionFatal::reject(
                            "request-lease-release",
                            release_error_message(&error),
                        )
                    })?;
                    if error.kind() == io::ErrorKind::ConnectionAborted {
                        return Err(NodeSessionFatal::Detached);
                    }
                    return Err(NodeSessionFatal::reject(
                        "shared-build-scheduling",
                        "shared build scheduling failed",
                    ));
                }
                drop(queue_affinity);
                crate::service::metrics::shared_build_admitted(queue_started.elapsed());
                tracing::info!(
                    event = "shared_build.queue.admitted",
                    backend_name = selected_target.name(),
                    backend_kind = selected_target.kind().as_str(),
                    duration_ms = queue_started.elapsed().as_millis(),
                    "shared build left queue for execution"
                );
                let substitution_started = std::time::Instant::now();
                let result = (|| -> io::Result<crate::backend::BuildResult> {
                    loop {
                        let result = match crate::service::activity::run("substitute", || {
                            check_cancelled(node_io.cancelled)?;
                            if speculative.is_some() {
                                return Ok(None);
                            }
                            for (_, path) in admitted.expected_outputs() {
                                if crate::persistence::provisional_output(database, path)
                                    .map_err(io::Error::other)?
                                {
                                    return Ok(None);
                                }
                            }
                            let paths = admitted
                                .expected_outputs()
                                .iter()
                                .map(|(_, path)| path.clone())
                                .collect::<Vec<_>>();
                            let local = store_query.query_valid_paths(&paths, false)?;
                            let all_local = paths.iter().all(|path| local.contains(path));
                            let fetch = output_substitution.allows_fetch(admitted)?;
                            tracing::debug!(event = "worker.build.output_substitution", session_id, derivation_path, policy = ?output_substitution, all_local, fetch);
                            if all_local {
                                return Ok(Some(crate::backend::BuildResult::new(
                                    crate::backend::BuildStatus::AlreadyValid,
                                    admitted.expected_outputs().to_vec(),
                                    crate::backend::OutputTrust::TrustedExecutor,
                                )?));
                            }
                            Ok(if fetch {
                                substitute_build_outputs(
                                    store_substitution,
                                    admitted.expected_outputs(),
                                )
                            } else {
                                None
                            })
                        }) {
                            Err(error) => Err(error),
                            Ok(Some(result)) => {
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
                            Ok(None) => {
                                crate::service::metrics::cache_substitution_finished(
                                    substitution_started.elapsed(),
                                    "miss",
                                );
                                // Every failure from here, a backend permit timeout included,
                                // must reach the shared-build failure handling below. An early
                                // return would leave the shared build unfinished, and later
                                // requests for the derivation would wait on it until they time out.
                                (|| -> io::Result<_> {
                                    check_cancelled(node_io.cancelled)?;
                                    let permit = match speculative
                                        .as_mut()
                                        .and_then(|inputs| inputs.permit.take())
                                    {
                                        Some(permit) => permit,
                                        None => build_executor
                                            .reserve_build(&execution, &required_features)?
                                            .ok_or_else(|| {
                                                io::Error::other(
                                                    "backend capacity reservation is unavailable",
                                                )
                                            })?,
                                    };
                                    check_cancelled(node_io.cancelled)?;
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
                                    .map_err(|error| {
                                        io::Error::other(format!(
                                            "shared build backend assignment failed: {:?}",
                                            error.failure(),
                                        ))
                                    })?;
                                    let policy_attempt =
                                        crate::persistence::read_shared_build_attempt(
                                            database,
                                            derivation_path,
                                        )
                                        .map_err(io::Error::other)?
                                        .ok_or_else(
                                            || io::Error::other("execution attempt unavailable"),
                                        )?;
                                    crate::persistence::set_attempt_output_substitution(
                                        database,
                                        policy_attempt.attempt_id,
                                        output_substitution,
                                    )?;
                                    if let Some(inputs) = &speculative {
                                        let attempt =
                                            crate::persistence::read_shared_build_attempt(
                                                database,
                                                derivation_path,
                                            )
                                            .map_err(io::Error::other)?
                                            .ok_or_else(|| {
                                                io::Error::other("missing speculative attempt")
                                            })?;
                                        crate::persistence::record_speculative_deadline(
                                            database,
                                            attempt.attempt_id,
                                            execution.timeout(),
                                        )
                                        .map_err(io::Error::other)?;
                                        crate::persistence::record_provisional_prerequisites(
                                            database,
                                            attempt.attempt_id,
                                            &inputs.prerequisites,
                                        )
                                        .map_err(io::Error::other)?;
                                    }
                                    tracing::debug!(
                                        event = "shared_build.dispatch.decision",
                                        derivation_path,
                                        request_id,
                                        backend_name = selected_target.name(),
                                        reason = "permit-assigned",
                                        speculative = speculative.is_some()
                                    );
                                    tracing::info!(
                                        event = "shared_build.backend.assigned",
                                        backend_name = selected_target.name(),
                                        backend_kind = selected_target.kind().as_str(),
                                        selection_priority = selected_target.selection_priority(),
                                        "shared build assigned available backend capacity"
                                    );
                                    crate::service::activity::run("execute", || {
                                        check_cancelled(node_io.cancelled)?;
                                        build_executor.execute_reserved(
                                    &execution,
                                    permit,
                                    &mut |chunk| {
                                        if selected_target.kind() != crate::backend::BackendKind::Nomad {
                                            tracing::debug!(event = "server.build.output", derivation_path, request_id, chunk_bytes = chunk.len());
                                        }
                                        (node_io.log)(NodeLog::Chunk(chunk))
                                    },
                                    &mut || {
                                        if (node_io.cancelled)()? { return Ok(true); }
                                        if speculative.is_none() { return Ok(false); }
                                        Ok(matches!(crate::persistence::read_provisional_prerequisites(database, derivation_path)
                                            .map_err(io::Error::other)?, crate::persistence::PrerequisiteState::Failed(_)))
                                    },
                                )
                                    })
                                })()
                            }
                        };
                        if result.as_ref().err().is_some_and(|error| {
                            error.get_ref().is_some_and(|source| {
                                source.is::<crate::nomad::backend::SpeculativePlacementWithdrawn>()
                            })
                        }) {
                            let attempt = crate::persistence::read_shared_build_attempt(
                                database,
                                derivation_path,
                            )
                            .map_err(io::Error::other)?
                            .ok_or_else(|| io::Error::other("missing withdrawn attempt"))?;
                            let current = attempt
                                .backend_execution_id
                                .as_deref()
                                .ok_or_else(|| io::Error::other("missing withdrawn execution"))?;
                            crate::persistence::retry_shared_build(
                                database,
                                derivation_path,
                                current,
                                &format!("{current}-placement"),
                                "speculative-placement-withdrawn",
                                &serde_json::json!({}),
                            )
                            .map_err(io::Error::other)?;
                            shared_build_scheduler.capacity_changed();
                            loop {
                                check_cancelled(node_io.cancelled)?;
                                if crate::persistence::speculative_deadline_expired(
                                    database,
                                    derivation_path,
                                )
                                .map_err(io::Error::other)?
                                {
                                    return Err(io::Error::new(
                                        io::ErrorKind::TimedOut,
                                        "speculative build deadline expired",
                                    ));
                                }
                                match crate::persistence::read_provisional_prerequisites(
                                    database,
                                    derivation_path,
                                )
                                .map_err(io::Error::other)?
                                {
                                    crate::persistence::PrerequisiteState::Succeeded => break,
                                    crate::persistence::PrerequisiteState::Failed(_) => {
                                        return Err(io::Error::other(
                                            "dependency validation failed",
                                        ));
                                    }
                                    crate::persistence::PrerequisiteState::Waiting => {
                                        std::thread::sleep(Duration::from_millis(10))
                                    }
                                }
                            }
                            let leases = execution
                                .input_closure()
                                .ok_or_else(|| io::Error::other("missing input closure"))?
                                .iter()
                                .filter(|path| {
                                    execution
                                        .store_local_inputs()
                                        .contains(path.store_path.as_bytes())
                                })
                                .enumerate()
                                .map(|(index, path)| {
                                    (
                                        format!("placement-{request_id}-{index}"),
                                        path.store_path.clone(),
                                        path.nar_size,
                                    )
                                })
                                .collect::<Vec<_>>();
                            let entries = leases
                                .iter()
                                .map(|(id, path, _)| {
                                    crate::store::retention::RetentionEntry::new(id, path)
                                })
                                .collect::<Vec<_>>();
                            let roots = store_retention.retain(&entries)?;
                            if let Err(error) =
                                crate::persistence::create_request_input_leases_with_limit(
                                    database,
                                    &request_id,
                                    maximum_retained_input_bytes,
                                    &leases,
                                )
                            {
                                store_retention.rollback(&roots)?;
                                return Err(io::Error::other(error));
                            }
                            shared_build_scheduler.capacity_changed();
                            shared_build_scheduler.wait_for_admission_with_cancellation(
                                derivation_path,
                                &mut || {
                                    if crate::persistence::speculative_deadline_expired(
                                        database,
                                        derivation_path,
                                    )
                                    .map_err(io::Error::other)?
                                    {
                                        return Err(io::Error::new(
                                            io::ErrorKind::TimedOut,
                                            "speculative build deadline expired",
                                        ));
                                    }
                                    (node_io.cancelled)()
                                },
                            )?;
                            execution.set_producers(crate::persistence::read_output_producers(
                                database,
                                execution.input_closure().ok_or_else(|| {
                                    io::Error::other("retained input closure is unavailable")
                                })?,
                            )?);
                            execution.clear_store_local_inputs();
                            speculative = None;
                            continue;
                        }
                        return result;
                    }
                })();
                match result {
                    Ok(result) => {
                        if let Some(failure) = result.failure() {
                            let build =
                                crate::persistence::read_shared_build(database, derivation_path)
                                    .map_err(|_| io::Error::other("shared build read failed"))?;
                            if !build.is_some_and(|build| {
                                build.state == crate::persistence::SharedBuildState::Failed
                            }) {
                                crate::persistence::complete_shared_build_failure(
                                    database,
                                    derivation_path,
                                    "nix-build-failure",
                                    &serde_json::json!({"nix_failure": failure}),
                                    output_retention.duration(),
                                )
                                .map_err(|_| {
                                    io::Error::other("shared build failure completion failed")
                                })?;
                            }
                        }
                        crate::service::metrics::build_execution_finished(
                            execution_started.elapsed(),
                            if result.failure().is_some() {
                                "failed"
                            } else {
                                "succeeded"
                            },
                            None,
                        );
                        if result.failure().is_some() {
                            leader.complete(Ok(result)).map_err(|_| {
                                io::Error::other("shared BuildDerivation execution failed")
                            })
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
                        let prerequisite = crate::persistence::read_provisional_prerequisites(
                            database,
                            derivation_path,
                        )
                        .map_err(io::Error::other)?;
                        let (classification, metadata) = match prerequisite {
                            crate::persistence::PrerequisiteState::Failed(path) => (
                                "dependency-failure",
                                serde_json::json!({"failed_prerequisite": path}),
                            ),
                            _ => (
                                "backend-failure",
                                serde_json::json!({"reason": execution_error_reason(&error), "timeout_phase": timeout_phase}),
                            ),
                        };
                        let _ = crate::persistence::complete_shared_build_failure(
                            database,
                            derivation_path,
                            classification,
                            &metadata,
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
            if let Some(inputs) = &mut speculative {
                drop(inputs.permit.take());
            }
            drop(preparation.take());
            if let Ok(Some(attempt)) =
                crate::persistence::read_shared_build_attempt(database, derivation_path)
            {
                tracing::debug!(
                    event = "shared_build.follower.linked",
                    derivation_path,
                    request_id,
                    session_id,
                    attempt_id = attempt.attempt_id,
                    reason = "shared-execution-in-progress"
                );
                attempt.trace_context.add_link(&tracing::Span::current());
            }
            let live_log_queue_bytes = build_executor
                .compatible_live_log_queue_bytes(admitted.system(), &required_features);
            let mut live_logs = follower.subscribe_logs(live_log_queue_bytes);
            crate::service::metrics::shared_build_follower();
            tracing::info!(
                event = "shared_build.coalescing.follower",
                backend_name = selected_target.name(),
                backend_kind = selected_target.kind().as_str(),
                "request joined shared-build leader"
            );
            if !(node_io.detached)() {
                (node_io.log)(NodeLog::Following)?;
            }
            let result = crate::service::activity::run("follow", || {
                follower.wait_timeout_with_logs(
                    execution.timeout(),
                    &mut live_logs,
                    &mut |chunk: &[u8]| (node_io.log)(NodeLog::Chunk(chunk)),
                )
            })?
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    "shared BuildDerivation follower wait timed out",
                )
            })?
            .map_err(|failure| match failure {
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
            })?;
            // Ordinary failure is durably terminal before registry completion.
            // Do not wait on a newer retry that may already replace that row.
            if result.failure().is_none() {
                wait_for_shared_build_terminal(database, derivation_path)?;
            }
            Ok(result)
        })(),
    };
    let mut result = match shared_result {
        Ok(result) => result,
        Err(error) => {
            let unavailable = error.kind() == io::ErrorKind::Unsupported;
            if let Some(request_started) = request_started {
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
            if let Err(release_error) =
                release_attached_request_leases(store_retention, database, session_id, &request_id)
            {
                return Err(NodeSessionFatal::reject(
                    "request-lease-release",
                    release_error_message(&release_error),
                ));
            }
            if (node_io.detached)() || error.kind() == io::ErrorKind::ConnectionAborted {
                return Err(NodeSessionFatal::Detached);
            }
            return Err(NodeSessionFatal::reject(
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
            ));
        }
    };
    if let Some(failure) = result.failure() {
        if let Err(error) =
            release_attached_request_leases(store_retention, database, session_id, &request_id)
        {
            return Err(NodeSessionFatal::reject(
                "request-lease-release",
                release_error_message(&error),
            ));
        }
        return Ok(NodeOutcome::Failed(failure.clone()));
    }
    let finalizing_attempt = if durable_execution_owned.get() {
        Some(
            crate::persistence::read_shared_build_attempt(database, derivation_path)
                .map_err(io::Error::other)?
                .ok_or_else(|| io::Error::other("node attempt unavailable"))?
                .attempt_id,
        )
    } else {
        None
    };
    tracing::debug!(event = "worker.build.finalization", derivation_path, request_id, session_id, attempt_id = ?finalizing_attempt, reason = if finalizing_attempt.is_some() { "owned-execution" } else { "shared-result" });
    let finalization_lock = finalizing_attempt
        .map(|_| crate::shared_build::completion::finalization_lock(derivation_path));
    let mut finalization_guard = None;
    if let Some(lock) = &finalization_lock {
        finalization_guard = Some(lock.lock().unwrap_or_else(|p| p.into_inner()));
        let current = crate::shared_build::completion::read_finalizing_attempt(
            database,
            derivation_path,
            finalizing_attempt,
        )?;
        if current.state == crate::persistence::SharedBuildState::Failed {
            release_attached_request_leases(store_retention, database, session_id, &request_id)?;
            if let Some(leader) = completion_owner.take() {
                let _ = leader.complete(Err(
                    crate::shared_build::SharedBuildTerminalFailure::Backend,
                ));
            }
            return Ok(NodeOutcome::Failed(crate::backend::BuildFailure {
                status: 9,
                message: "shared build finalization failed".into(),
            }));
        }
    }
    let validation_started = std::time::Instant::now();
    let output_paths = if result.gateway_validated() {
        result
            .outputs()
            .iter()
            .map(|(_, path)| {
                String::from_utf8(path.clone()).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "invalid validated output path")
                })
            })
            .collect::<io::Result<Vec<_>>>()
    } else {
        crate::service::activity::run("validate-outputs", || {
            validate_build_outputs(&result, admitted, store_export)
        })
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
                let build = crate::persistence::read_shared_build(database, derivation_path)
                    .map_err(|error| io::Error::other(shared_build_error_message(&error)))?
                    .ok_or_else(|| io::Error::other("shared build is missing"))?;
                if build.state == crate::persistence::SharedBuildState::Running
                    && let Err(error) =
                        crate::persistence::collect_shared_build(database, derivation_path)
                {
                    return Err(NodeSessionFatal::reject(
                        "shared-build-state",
                        shared_build_error_message(&error),
                    ));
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
            if let Err(release_error) =
                release_attached_request_leases(store_retention, database, session_id, &request_id)
            {
                return Err(NodeSessionFatal::reject(
                    "request-lease-release",
                    release_error_message(&release_error),
                ));
            }
            if (node_io.detached)() {
                return Err(NodeSessionFatal::Detached);
            }
            return Err(NodeSessionFatal::reject(
                "build-derivation-failed",
                "BuildDerivation execution failed",
            ));
        }
    };
    if speculative.is_some() && durable_execution_owned.get() {
        let metadata = serde_json::json!({"status": "built", "outputs": result.outputs().iter().map(|(name, path)|
            serde_json::json!({"name": String::from_utf8_lossy(name), "path": String::from_utf8_lossy(path)})).collect::<Vec<_>>()});
        let state = crate::persistence::read_shared_build(database, derivation_path)
            .map_err(io::Error::other)?
            .ok_or_else(|| io::Error::other("speculative build unavailable"))?
            .state;
        if !matches!(
            state,
            crate::persistence::SharedBuildState::Provisional
                | crate::persistence::SharedBuildState::Succeeded
        ) {
            crate::persistence::defer_shared_build_success(database, derivation_path, &metadata)
                .map_err(io::Error::other)?;
        }
        drop(finalization_guard.take());
        loop {
            let expired =
                crate::persistence::speculative_deadline_expired(database, derivation_path)
                    .map_err(io::Error::other)?;
            let prerequisites =
                crate::persistence::read_provisional_prerequisites(database, derivation_path)
                    .map_err(io::Error::other)?;
            if expired
                || (!matches!(
                    prerequisites,
                    crate::persistence::PrerequisiteState::Failed(_)
                ) && (node_io.cancelled)()?)
            {
                crate::persistence::complete_shared_build_failure(
                    database,
                    derivation_path,
                    if expired { "timeout" } else { "cancelled" },
                    &serde_json::json!({"stage":"provisional-wait"}),
                    output_retention.duration(),
                )
                .map_err(io::Error::other)?;
                release_attached_request_leases(
                    store_retention,
                    database,
                    session_id,
                    &request_id,
                )?;
                shared_build_scheduler.capacity_changed();
                if let Some(leader) = completion_owner.take() {
                    let _ = leader.complete(Err(
                        crate::shared_build::SharedBuildTerminalFailure::Backend,
                    ));
                }
                if expired {
                    return Ok(NodeOutcome::Failed(crate::backend::BuildFailure {
                        status: 10,
                        message: "speculative build deadline expired".into(),
                    }));
                }
                return Err(NodeSessionFatal::Detached);
            }
            match prerequisites {
                crate::persistence::PrerequisiteState::Succeeded => break,
                crate::persistence::PrerequisiteState::Failed(failed_prerequisite) => {
                    crate::persistence::complete_shared_build_failure(
                        database,
                        derivation_path,
                        "dependency-failure",
                        &serde_json::json!({"failed_prerequisite": failed_prerequisite}),
                        output_retention.duration(),
                    )
                    .map_err(io::Error::other)?;
                    release_attached_request_leases(
                        store_retention,
                        database,
                        session_id,
                        &request_id,
                    )?;
                    if let Some(leader) = completion_owner.take() {
                        leader
                            .complete(Err(
                                crate::shared_build::SharedBuildTerminalFailure::Backend,
                            ))
                            .map_err(|_| {
                                io::Error::other("dependency failure completion failed")
                            })?;
                    }
                    return Ok(NodeOutcome::Failed(crate::backend::BuildFailure {
                        status: 10,
                        message: "dependency validation failed".into(),
                    }));
                }
                crate::persistence::PrerequisiteState::Waiting => {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }
    // Never hold a completion guard while waiting for prerequisites above.
    if finalization_guard.is_none()
        && let Some(lock) = &finalization_lock
    {
        finalization_guard = Some(lock.lock().unwrap_or_else(|p| p.into_inner()));
        let current = crate::shared_build::completion::read_finalizing_attempt(
            database,
            derivation_path,
            finalizing_attempt,
        )?;
        if current.state == crate::persistence::SharedBuildState::Failed {
            release_attached_request_leases(store_retention, database, session_id, &request_id)?;
            if let Some(leader) = completion_owner.take() {
                let _ = leader.complete(Err(
                    crate::shared_build::SharedBuildTerminalFailure::Backend,
                ));
            }
            return Ok(NodeOutcome::Failed(crate::backend::BuildFailure {
                status: 9,
                message: "shared build finalization failed".into(),
            }));
        }
        if !result.gateway_validated() {
            validate_build_outputs(&result, admitted, store_export)?;
        }
    }
    let _finalization_guard = finalization_guard;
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
    let retained_outputs = match crate::service::activity::run("retain-outputs", || {
        store_retention.retain(&output_entries)
    }) {
        Ok(retained) => {
            retention_batch_event("retain", "output", output_entries.len(), "succeeded", None);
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
                    database,
                    derivation_path,
                    "output-retention-failure",
                    &serde_json::json!({"stage": "root"}),
                    output_retention.duration(),
                )
                .map_err(|failure| io::Error::other(shared_build_error_message(&failure)))?;
                shared_build_scheduler.capacity_changed();
            }
            if let Err(release_error) =
                release_attached_request_leases(store_retention, database, session_id, &request_id)
            {
                return Err(NodeSessionFatal::reject(
                    "request-lease-release",
                    release_error_message(&release_error),
                ));
            }
            return Err(NodeSessionFatal::reject(
                "gateway-store-retention",
                "gateway store retention failed",
            ));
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
            return Err(NodeSessionFatal::reject(
                "gateway-store-retention",
                "gateway store retention failed",
            ));
        }
        retention_batch_event(
            "rollback",
            "output",
            output_entries.len(),
            "succeeded",
            None,
        );
        if let Err(release_error) =
            release_attached_request_leases(store_retention, database, session_id, &request_id)
        {
            return Err(NodeSessionFatal::reject(
                "request-lease-release",
                release_error_message(&release_error),
            ));
        }
        return Err(NodeSessionFatal::reject(
            "store-lease-state",
            "store lease state operation failed",
        ));
    }
    if let Err(error) =
        release_attached_request_leases(store_retention, database, session_id, &request_id)
    {
        if durable_execution_owned.get() {
            crate::persistence::complete_shared_build_failure(
                database,
                derivation_path,
                "request-release-failure",
                &serde_json::json!({"stage": "completion-release"}),
                output_retention.duration(),
            )
            .map_err(|failure| io::Error::other(shared_build_error_message(&failure)))?;
            shared_build_scheduler.capacity_changed();
        }
        return Err(NodeSessionFatal::reject(
            "request-lease-release",
            release_error_message(&error),
        ));
    }
    let build_already_succeeded = crate::persistence::read_shared_build(database, derivation_path)
        .ok()
        .flatten()
        .is_some_and(|build| build.state == crate::persistence::SharedBuildState::Succeeded);
    if durable_execution_owned.get()
        && !build_already_succeeded
        && let Some(hook) = output_hook
        && hook.run(&output_paths).is_err()
    {
        crate::persistence::complete_shared_build_failure(
            database,
            derivation_path,
            "output-hook-failure",
            &serde_json::json!({"stage": "output-hook"}),
            output_retention.duration(),
        )
        .map_err(io::Error::other)?;
        shared_build_scheduler.capacity_changed();
        for (lease_id, _) in &output_leases {
            crate::persistence::release_store_lease(database, lease_id)
                .map_err(io::Error::other)?;
        }
        store_retention.rollback(&retained_outputs)?;
        if let Some(leader) = completion_owner.take() {
            let _ = leader.complete(Err(
                crate::shared_build::SharedBuildTerminalFailure::Backend,
            ));
        }
        return Ok(NodeOutcome::Failed(crate::backend::BuildFailure {
            status: 9,
            message: "output hook command failed".into(),
        }));
    }
    if durable_execution_owned.get()
        && !build_already_succeeded
        && database.post_build_hooks_enabled()
        && let Err(error) = crate::service::hook_delivery::prepare_outputs(
            database,
            derivation_path,
            store_retention,
            &output_paths,
        )
    {
        crate::persistence::complete_shared_build_failure(
            database,
            derivation_path,
            "hook_delivery-retention-failure",
            &serde_json::json!({"stage": "hook_delivery-retention"}),
            output_retention.duration(),
        )
        .map_err(|failure| io::Error::other(shared_build_error_message(&failure)))?;
        return Err(NodeSessionFatal::reject(
            "gateway-store-retention",
            &error.to_string(),
        ));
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
        return Err(NodeSessionFatal::reject(
            "shared-build-state",
            &format!("shared build completion failed: {:?}", error.failure()),
        ));
    }
    if durable_execution_owned.get() {
        shared_build_scheduler.capacity_changed();
        let completed = crate::persistence::read_shared_build(database, derivation_path)
            .map_err(io::Error::other)?
            .ok_or_else(|| io::Error::other("completed shared build unavailable"))?;
        if completed.state != crate::persistence::SharedBuildState::Succeeded {
            for (lease_id, _) in &output_leases {
                crate::persistence::release_store_lease(database, lease_id)
                    .map_err(io::Error::other)?;
            }
            store_retention.rollback(&retained_outputs)?;
            crate::service::hook_delivery::reconcile_released_roots(database, store_retention)?;
            if let Some(leader) = completion_owner.take() {
                let _ = leader.complete(Err(
                    crate::shared_build::SharedBuildTerminalFailure::Backend,
                ));
            }
            return Ok(NodeOutcome::Failed(crate::backend::BuildFailure {
                status: 10,
                message: if completed.failure_classification.as_deref() == Some("timeout") {
                    "speculative build deadline expired"
                } else {
                    "dependency validation failed"
                }
                .into(),
            }));
        }
    }
    if let Some(leader) = completion_owner.take() {
        result.mark_gateway_validated();
        leader
            .complete(Ok(result.clone()))
            .map_err(|_| io::Error::other("shared BuildDerivation completion failed"))?;
    }
    tracing::info!(
        event = "worker.build_derivation.completed",
        output_count = result.outputs().len(),
        status = ?result.status(),
        "BuildDerivation execution completed"
    );
    Ok(NodeOutcome::Succeeded {
        cached: result.status() == BuildStatus::AlreadyValid,
        audit_status: "succeeded",
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{BackendKind, BackendPermit, BackendPool, BackendTarget, BuildResult};
    use crate::service::disk_reserve::{DiskReserveProbe, Filesystem, ProbeError};
    use crate::store::retention::{
        ReleasedRetentionEntry, RetainedPath, RetentionEntry, StoreRetentionBackend,
    };

    struct Query;
    impl QueryValidPathsStore for Query {
        fn query_valid_paths(
            &mut self,
            _: &[Vec<u8>],
            substitute: bool,
        ) -> io::Result<Vec<Vec<u8>>> {
            assert!(!substitute, "local validity must never fetch outputs");
            Ok(Vec::new())
        }
        fn query_missing(
            &mut self,
            _: &[Vec<u8>],
        ) -> io::Result<crate::store::query::MissingPaths> {
            panic!("node execution never queries missing targets")
        }
    }

    struct Export;
    impl crate::store::export::StoreExportBackend for Export {
        fn store_uri(&self) -> &str {
            "unused"
        }
        fn query_path_info(
            &mut self,
            _: &Path,
        ) -> io::Result<crate::store::promotion::RegisteredPathInfo> {
            Err(io::ErrorKind::NotFound.into())
        }
        fn export_nar(
            &mut self,
            _: &crate::store::export::StoreExportRequest,
            _: u64,
            _: &mut dyn io::Write,
        ) -> io::Result<()> {
            panic!("failed execution has no output NAR")
        }
    }

    struct Retention;
    impl StoreRetentionBackend for Retention {
        fn hook_delivery_lock(&self) -> io::Result<std::fs::File> {
            panic!("no successful outputs")
        }
        fn retain(&mut self, entries: &[RetentionEntry]) -> io::Result<Vec<RetainedPath>> {
            assert!(entries.is_empty());
            Ok(Vec::new())
        }
        fn rollback(&mut self, entries: &[RetainedPath]) -> io::Result<()> {
            assert!(entries.is_empty());
            Ok(())
        }
        fn release(&mut self, entries: &[ReleasedRetentionEntry]) -> io::Result<()> {
            assert!(entries.is_empty());
            Ok(())
        }
    }

    struct Probe(u64);
    impl DiskReserveProbe for Probe {
        fn probe(&self, _: &Path) -> Result<Filesystem, ProbeError> {
            Ok(Filesystem::new(1, self.0))
        }
    }

    struct Backend {
        pool: BackendPool,
        unavailable: bool,
        calls: usize,
        success: bool,
    }
    impl BuildBackend for Backend {
        fn selected_target(&self, _: &str, _: &[&str]) -> io::Result<BackendTarget> {
            Ok(self.pool.targets().next().unwrap().clone())
        }
        fn reserve_target(
            &self,
            system: &str,
            features: &[&str],
        ) -> io::Result<Option<BackendPermit>> {
            self.pool
                .acquire(system, features, Duration::from_secs(1))
                .map(Some)
        }
        fn execute_with_logs(
            &mut self,
            execution: &BuildExecution<'_>,
            logs: &mut dyn FnMut(&[u8]) -> io::Result<()>,
            cancelled: &mut dyn FnMut() -> io::Result<bool>,
        ) -> io::Result<BuildResult> {
            assert_eq!(
                execution.input_closure().unwrap().len(),
                execution.store_local_inputs().len()
            );
            self.calls += 1;
            assert!(!cancelled()?);
            logs(b"node-log\n")?;
            if self.success {
                let mut result = BuildResult::new(
                    BuildStatus::Built,
                    execution.build().expected_outputs().to_vec(),
                    crate::backend::OutputTrust::TrustedExecutor,
                )?;
                result.mark_gateway_validated();
                return Ok(result);
            }
            if self.unavailable {
                Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "unavailable test backend",
                ))
            } else {
                BuildResult::failed(crate::backend::BuildFailure {
                    status: 9,
                    message: "builder exited 3".into(),
                })
            }
        }
    }

    fn run_node(
        available_bytes: u64,
        unavailable: bool,
        detached: bool,
    ) -> (NodeOutcome, usize, Vec<Vec<u8>>, i64, i64) {
        run_node_with_cancellation(available_bytes, unavailable, detached, usize::MAX)
    }

    fn run_node_with_cancellation(
        available_bytes: u64,
        unavailable: bool,
        detached: bool,
        cancel_at: usize,
    ) -> (NodeOutcome, usize, Vec<Vec<u8>>, i64, i64) {
        run_prepared_node(available_bytes, unavailable, detached, cancel_at, None)
    }

    fn run_prepared_node(
        available_bytes: u64,
        unavailable: bool,
        detached: bool,
        cancel_at: usize,
        speculative_child: Option<bool>,
    ) -> (NodeOutcome, usize, Vec<Vec<u8>>, i64, i64) {
        run_prepared_node_with_hook(
            available_bytes,
            unavailable,
            detached,
            cancel_at,
            speculative_child,
            None,
        )
    }

    pub(super) fn run_prepared_node_with_hook(
        available_bytes: u64,
        unavailable: bool,
        detached: bool,
        cancel_at: usize,
        speculative_child: Option<bool>,
        hook: Option<&crate::service::output_hook::OutputHook>,
    ) -> (NodeOutcome, usize, Vec<Vec<u8>>, i64, i64) {
        run_prepared_node_with_original(
            available_bytes,
            unavailable,
            detached,
            cancel_at,
            speculative_child,
            hook,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn run_prepared_node_with_original(
        available_bytes: u64,
        unavailable: bool,
        detached: bool,
        cancel_at: usize,
        speculative_child: Option<bool>,
        hook: Option<&crate::service::output_hook::OutputHook>,
        capture: Option<(bool, bool)>,
    ) -> (NodeOutcome, usize, Vec<Vec<u8>>, i64, i64) {
        let fixture = telchar_test_support::postgres::PostgresFixture::start();
        crate::persistence::migrate(fixture.url()).unwrap();
        if capture.is_some_and(|(_, fail)| fail) {
            fixture.connect().batch_execute("CREATE FUNCTION reject_original() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.original_derivation IS NOT NULL THEN RAISE EXCEPTION 'auxiliary capture unavailable'; END IF; RETURN NEW; END $$; CREATE TRIGGER reject_original BEFORE UPDATE ON shared_builds FOR EACH ROW EXECUTE FUNCTION reject_original()").unwrap();
        }
        let database = crate::persistence::Database::connect(fixture.url()).unwrap();
        crate::persistence::open_protocol_session(
            &database,
            "node-session",
            &"f".repeat(64),
            "ssh-pubkey:SHA256:test",
            "audit",
            "quota",
        )
        .unwrap();
        let target =
            BackendTarget::new("local", BackendKind::Local, "x86_64-linux", [] as [&str; 0])
                .unwrap();
        let mut request = BuildRequest::from_stored_derivation(
            b"/nix/store/22222222222222222222222222222222-node.drv",
            br#"Derive([("out","/nix/store/11111111111111111111111111111111-node","","")],[],[],"x86_64-linux","/bin/sh",[],[("out","/nix/store/11111111111111111111111111111111-node")])"#,
            std::slice::from_ref(&target),
        ).unwrap();
        let local_input = "/nix/store/33333333333333333333333333333333-parent";
        let parent = "/nix/store/44444444444444444444444444444444-parent.drv";
        if speculative_child.is_some() {
            request.set_input_closure(vec![local_input.as_bytes().to_vec()]);
            crate::persistence::claim_shared_build(
                &database,
                parent,
                &[3; 32],
                "local",
                BackendKind::Local,
                BackendKind::Local.capabilities(),
                None,
                &[local_input],
            )
            .unwrap();
            crate::persistence::start_shared_build(&database, parent).unwrap();
            crate::persistence::collect_shared_build(&database, parent).unwrap();
        }
        let mut backend = Backend {
            pool: BackendPool::new(vec![target], vec![1]).unwrap(),
            unavailable,
            calls: 0,
            success: speculative_child == Some(true),
        };
        let scheduler =
            crate::shared_build::scheduler::SharedBuildScheduler::new(database.clone(), |_| {
                crate::service::config::SchedulingLimits::new(4, 1).unwrap()
            })
            .unwrap();
        let registry = crate::shared_build::SharedBuildRegistry::new();
        let preparation = scheduler
            .stage_ready_nodes(&[std::str::from_utf8(request.derivation_path()).unwrap()])
            .unwrap()
            .pop();
        let speculative = speculative_child.map(|_| SpeculativeInputs {
            required_node: None,
            permit: Some(
                backend
                    .pool
                    .acquire_target("local", Duration::ZERO)
                    .unwrap(),
            ),
            prerequisites: vec![
                crate::persistence::read_shared_build_attempt(&database, parent)
                    .unwrap()
                    .unwrap()
                    .attempt_id,
            ],
            paths: vec![crate::store::closure::ClosurePath {
                store_path: local_input.into(),
                nar_hash: "0".repeat(64),
                nar_size: 1,
                references: Vec::new(),
                deriver: None,
                content_address: None,
            }],
        });
        let roots = tempfile::tempdir().unwrap();
        let mut retention = crate::store::retention::filesystem_backend(roots.path()).unwrap();
        let observer = if speculative_child == Some(true) {
            let database = database.clone();
            let root_directory = roots.path().to_path_buf();
            Some(std::thread::spawn(move || {
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                loop {
                    if crate::persistence::read_shared_build(
                        &database,
                        "/nix/store/22222222222222222222222222222222-node.drv",
                    )
                    .unwrap()
                    .is_some_and(|build| {
                        build.state == crate::persistence::SharedBuildState::Provisional
                    }) {
                        break;
                    }
                    assert!(
                        std::time::Instant::now() < deadline,
                        "child never became provisional"
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
                assert_eq!(
                    std::fs::read_dir(root_directory).unwrap().count(),
                    0,
                    "provisional output was rooted"
                );
                crate::persistence::complete_shared_build_success(
                    &database,
                    parent,
                    &serde_json::json!({"status":"built"}),
                    Duration::from_secs(3600),
                )
                .unwrap();
            }))
        } else {
            None
        };
        let mut failed_retention = Retention;
        let mut cancellation_checks = 0;
        let mut logs = Vec::new();
        let outcome = execute_admitted_node(
            NodeContext {
                speculative,
                store_query: &mut Query,
                build_executor: &mut backend,
                store_export: &mut Export,
                store_closure: &mut crate::store::closure::UnavailableStoreClosureBackend,
                store_retention: if speculative_child == Some(true) {
                    retention.as_mut()
                } else {
                    &mut failed_retention
                },
                store_substitution: &mut crate::store::substitution::UnavailableStoreSubstitution,
                database: &database,
                session_id: "node-session",
                audit_subject: "audit",
                quota_subject: "quota",
                output_retention: crate::service::deployment::OutputRetention::default(),
                output_hook: hook,
                original_derivation: capture.map(|_| b"exact original\0\xff".as_slice()),
                retain_original_derivations: capture.is_none_or(|(enabled, _)| enabled),
                output_substitution: Default::default(),
                publication_policy: Default::default(),
                maximum_retained_input_bytes: u64::MAX,
                disk_reserve: crate::service::disk_reserve::DiskReserve::parse("1").unwrap(),
                disk_probe: &Probe(available_bytes),
                store_directory: Path::new("/unused"),
                shared_builds: &registry,
                shared_build_scheduler: &scheduler,
                scheduling_limits: crate::service::config::SchedulingLimits::new(4, 1).unwrap(),
                request_backend_counts: std::collections::BTreeMap::new(),
                build_mode: 0,
                requested_system: b"x86_64-linux",
                request_started: None,
                preparation,
            },
            &mut request,
            NodeIo {
                log: &mut |event| {
                    match event {
                        NodeLog::Chunk(chunk) => logs.push(chunk.to_vec()),
                        NodeLog::Following => panic!("only one node"),
                    };
                    Ok(())
                },
                cancelled: &mut || {
                    cancellation_checks += 1;
                    Ok(cancellation_checks >= cancel_at)
                },
                detached: &|| detached,
            },
        );
        if let Some(observer) = observer {
            observer.join().unwrap();
        }
        let mut connection = fixture.connect();
        let requests = connection
            .query_one("SELECT count(*) FROM build_requests", &[])
            .unwrap()
            .get(0);
        let attached = connection
            .query_one(
                "SELECT count(*) FROM request_attachments WHERE state = 'attached'",
                &[],
            )
            .unwrap()
            .get(0);
        if requests > 0 {
            let build = crate::persistence::read_shared_build(
                &database,
                std::str::from_utf8(request.derivation_path()).unwrap(),
            )
            .unwrap()
            .unwrap();
            assert_eq!(
                build.state,
                if matches!(outcome, NodeOutcome::Succeeded { .. }) {
                    crate::persistence::SharedBuildState::Succeeded
                } else {
                    crate::persistence::SharedBuildState::Failed
                }
            );
            assert_eq!(
                attached, 0,
                "terminal failure releases requester attachment"
            );
        }
        if let Some((enabled, fails)) = capture {
            let original: Option<Vec<u8>> = connection
                .query_one("SELECT original_derivation FROM shared_builds", &[])
                .unwrap()
                .get(0);
            assert_eq!(
                original.as_deref(),
                (enabled && !fails).then_some(b"exact original\0\xff".as_slice())
            );
        }
        (outcome, backend.calls, logs, requests, attached)
    }

    #[test]
    fn original_capture_toggle_and_auxiliary_failure_never_change_execution() {
        for capture in [(true, false), (false, false), (true, true)] {
            let (outcome, calls, _, _, attached) = run_prepared_node_with_original(
                2,
                false,
                false,
                usize::MAX,
                None,
                None,
                Some(capture),
            );
            assert!(matches!(outcome, NodeOutcome::Failed(_)));
            assert_eq!(calls, 1);
            assert_eq!(attached, 0);
        }
    }

    #[test]
    fn speculative_node_executes_with_worker_inputs_absent_from_gateway_and_releases_on_failure() {
        let (outcome, calls, _, _, attached) =
            run_prepared_node(1024, false, false, usize::MAX, Some(false));
        assert!(matches!(outcome, NodeOutcome::Failed(_)));
        assert_eq!(calls, 1);
        assert_eq!(attached, 0);
    }

    #[test]
    fn speculative_node_waits_unrooted_until_parent_validation_before_returning_success() {
        let (outcome, calls, _, _, attached) =
            run_prepared_node(1024, false, false, usize::MAX, Some(true));
        assert!(matches!(outcome, NodeOutcome::Succeeded { .. }));
        assert_eq!(calls, 1);
        assert_eq!(attached, 0);
    }

    #[test]
    fn execute_admitted_node_cancellation_cleans_up_before_substitution_or_dispatch() {
        // Queue wait, substitution, before/after permit reservation, and dispatch.
        for cancel_at in 1..=5 {
            let (outcome, calls, logs, requests, attached) =
                run_node_with_cancellation(2, false, false, cancel_at);
            assert!(matches!(
                outcome,
                NodeOutcome::SessionFatal(NodeSessionFatal::Detached)
            ));
            assert_eq!(
                (calls, requests, attached),
                (0, 1, 0),
                "checkpoint {cancel_at}"
            );
            assert!(logs.is_empty());
        }
    }

    #[test]
    fn execute_admitted_node_returns_disk_rejection_before_request_or_backend() {
        let (outcome, calls, logs, requests, attached) = run_node(0, false, false);
        assert!(
            matches!(outcome, NodeOutcome::SessionFatal(NodeSessionFatal::Reject { rejection: "gateway-disk-reserve", message }) if message == "gateway disk reserve exceeded")
        );
        assert_eq!((calls, requests, attached), (0, 0, 0));
        assert!(logs.is_empty());
    }

    #[test]
    fn execute_admitted_node_returns_ordinary_failure_after_durable_cleanup() {
        let (outcome, calls, logs, requests, _) = run_node(2, false, false);
        assert!(
            matches!(outcome, NodeOutcome::Failed(failure) if failure.status == 9 && failure.message == "builder exited 3")
        );
        assert_eq!((calls, requests), (1, 1));
        assert_eq!(logs, [b"node-log\n".to_vec()]);
    }

    #[test]
    fn execute_admitted_node_returns_infrastructure_rejection_after_durable_cleanup() {
        let (outcome, calls, _, _, _) = run_node(2, true, false);
        assert!(
            matches!(outcome, NodeOutcome::SessionFatal(NodeSessionFatal::Reject { rejection: "execution-unavailable", message }) if message == "BuildDerivation execution is unavailable")
        );
        assert_eq!(calls, 1);
    }

    #[test]
    fn execute_admitted_node_preserves_detached_infrastructure_error_without_rejection() {
        let (outcome, calls, _, _, _) = run_node(2, true, true);
        assert!(matches!(
            outcome,
            NodeOutcome::SessionFatal(NodeSessionFatal::Detached)
        ));
        assert_eq!(calls, 1);
    }
}

#[cfg(test)]
mod output_hook_tests {
    use super::*;

    #[test]
    fn output_hook_failure_blocks_owned_success_after_prerequisite_validation() {
        for command in [
            "cat >/dev/null; exit 7",
            "cat >/dev/null; while :; do :; done",
        ] {
            let hook = crate::service::output_hook::OutputHook::new(
                "/bin/sh",
                ["-c", command],
                Duration::from_millis(100),
                1024,
            )
            .unwrap();
            let (outcome, calls, _, _, _) = super::tests::run_prepared_node_with_hook(
                1024,
                false,
                false,
                usize::MAX,
                Some(true),
                Some(&hook),
            );
            assert!(
                matches!(&outcome, NodeOutcome::Failed(failure) if failure.message == "output hook command failed"),
                "{outcome:?}"
            );
            assert_eq!(calls, 1);
        }
    }
}
