//! Owns the callback listener and drives authenticated input, build, log, output, and completion sessions.

use super::transfer_codec::{encode_offer, maximum_encoded_chunk};
use std::io;
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use crate::nomad::authentication::{
    HmacCallbackVerifier, HmacVerificationPolicy, WorkloadIdentityPolicy, WorkloadIdentityVerifier,
};
use crate::nomad::callback::{
    CallbackAdmission, CallbackResolver, PostgresCallbackExecutionResolver,
    PostgresReplayAuthority, decode_authentication,
};
use crate::nomad::callback_http::{CallbackHttpLimits, accept_connection};
use crate::nomad::protocol::{
    BuildOutcome, BuildResultMetadata, BuildSpecification, Direction, Frame, FrameKind,
    InputManifest, NarMetadata, OutputReceipt, PathManifestEntry, PathSet, ProtocolLimits,
    TransferSession, decode_metadata, encode_metadata, read_frame, write_frame,
};
use crate::service::config::{
    NomadBackendConfig, NomadCallbackConfig, NomadTransferAuthentication,
};
use crate::store::closure::{GatewayStoreClosureBackend, StoreClosureBackend};
use crate::store::daemon::{GatewayStoreConnection, GatewayStoreEndpoint};

pub struct NomadCallbackService {
    shutdown: Arc<AtomicBool>,
    connections: Arc<Mutex<std::collections::BTreeMap<u64, TcpStream>>>,
    workers: Arc<Mutex<Vec<std::thread::JoinHandle<()>>>>,
    listener: Option<std::thread::JoinHandle<io::Result<()>>>,
    drain_timeout: std::time::Duration,
}

struct CallbackAvailability {
    shared_builds: Arc<crate::shared_build::SharedBuildRegistry>,
    unavailable_since: Option<Instant>,
}

impl CallbackAvailability {
    fn new(shared_builds: Arc<crate::shared_build::SharedBuildRegistry>) -> Self {
        Self {
            shared_builds,
            unavailable_since: None,
        }
    }

    fn accept_ready(&mut self) {
        self.unavailable_since = None;
        self.shared_builds.set_callback_available(true);
    }

    fn accept_failed(&mut self, error: &io::Error, now: Instant) -> io::Result<()> {
        self.shared_builds.set_callback_available(false);
        if !matches!(
            error.raw_os_error(),
            Some(libc::ENFILE | libc::EMFILE | libc::ENOBUFS | libc::ENOMEM)
        ) && error.kind() != io::ErrorKind::Interrupted
        {
            return Err(io::Error::new(
                error.kind(),
                "Nomad callback listener failed",
            ));
        }
        let since = *self.unavailable_since.get_or_insert(now);
        if now.saturating_duration_since(since) >= Duration::from_secs(30) {
            return Err(io::Error::other("Nomad callback listener recovery expired"));
        }
        Ok(())
    }
}

impl Drop for CallbackAvailability {
    fn drop(&mut self) {
        self.shared_builds.set_callback_available(false);
    }
}

impl NomadCallbackService {
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        listener: TcpListener,
        callback: NomadCallbackConfig,
        database: crate::persistence::Database,
        backends: Vec<NomadBackendConfig>,
        gateway_store: GatewayStoreEndpoint,
        output_retention: std::time::Duration,
        shared_builds: Arc<crate::shared_build::SharedBuildRegistry>,
        hook_delivery_store: Option<crate::store::runtime::GatewayStoreRuntime>,
        object_admission: crate::service::transfer_limits::ObjectAdmissionState,
        output_hook: Option<crate::service::output_hook::OutputHook>,
    ) -> io::Result<Self> {
        listener.set_nonblocking(true)?;
        let shutdown = Arc::new(AtomicBool::new(false));
        let connections = Arc::new(Mutex::new(std::collections::BTreeMap::new()));
        let workers = Arc::new(Mutex::new(Vec::<std::thread::JoinHandle<()>>::new()));
        let listener_shutdown = Arc::clone(&shutdown);
        let listener_connections = Arc::clone(&connections);
        let listener_workers = Arc::clone(&workers);
        let active = Arc::new(Mutex::new(0_usize));
        let next_connection = Arc::new(AtomicU64::new(0));
        let drain_timeout = callback.shutdown_drain_timeout();
        let listener = std::thread::spawn(move || {
            let mut availability = CallbackAvailability::new(Arc::clone(&shared_builds));
            while !listener_shutdown.load(Ordering::Acquire) {
                {
                    let mut workers = listener_workers
                        .lock()
                        .map_err(|_| io::Error::other("Nomad callback worker lock failed"))?;
                    let mut index = 0;
                    while index < workers.len() {
                        if workers[index].is_finished() {
                            workers
                                .swap_remove(index)
                                .join()
                                .map_err(|_| io::Error::other("Nomad callback worker panicked"))?;
                        } else {
                            index += 1;
                        }
                    }
                }
                let mut connection = match listener.accept() {
                    Ok((connection, _)) => connection,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        if availability.unavailable_since.is_some() {
                            match std::fs::File::open("/dev/null") {
                                Ok(_) => availability.accept_ready(),
                                Err(error) => availability.accept_failed(&error, Instant::now())?,
                            }
                        }
                        std::thread::sleep(std::time::Duration::from_millis(10));
                        continue;
                    }
                    Err(error) => {
                        availability.accept_failed(&error, Instant::now())?;
                        tracing::warn!(event = "nomad.callback.listener_unavailable", error_kind = ?error.kind(), "Nomad callback listener admission closed");
                        std::thread::sleep(Duration::from_millis(100));
                        continue;
                    }
                };
                let Some(permit) =
                    ConnectionPermit::acquire(Arc::clone(&active), callback.maximum_connections())
                else {
                    tracing::warn!(
                        event = "nomad.callback.connection_rejected",
                        reason = "capacity"
                    );
                    continue;
                };
                let identity = next_connection.fetch_add(1, Ordering::Relaxed);
                let shutdown_connection = match connection.try_clone() {
                    Ok(connection) => connection,
                    Err(error) => {
                        availability.accept_failed(&error, Instant::now())?;
                        std::thread::sleep(Duration::from_millis(100));
                        continue;
                    }
                };
                availability.accept_ready();
                let mut registered = listener_connections
                    .lock()
                    .map_err(|_| io::Error::other("Nomad callback registry lock failed"))?;
                registered.insert(identity, shutdown_connection);
                drop(registered);
                let callback = callback.clone();
                let database = database.clone();
                let backends = backends.clone();
                let connections = Arc::clone(&listener_connections);
                let gateway_store = gateway_store.clone();
                let shared_builds = Arc::clone(&shared_builds);
                let hook_delivery_store = hook_delivery_store.clone();
                let object_admission = object_admission.clone();
                let output_hook = output_hook.clone();
                let worker = std::thread::spawn(move || {
                    let _permit = permit;
                    crate::service::metrics::nomad_callback_started();
                    let result = serve_connection(
                        &mut connection,
                        &callback,
                        &database,
                        &backends,
                        &gateway_store,
                        output_retention,
                        &shared_builds,
                        hook_delivery_store.as_ref(),
                        &object_admission,
                        output_hook.as_ref(),
                    );
                    match result {
                        Ok(()) => crate::service::metrics::nomad_callback_finished("succeeded"),
                        Err(error) => {
                            crate::service::metrics::nomad_callback_finished("failed");
                            tracing::warn!(
                                event = "nomad.callback.connection_failed",
                                reason = %error,
                                error_chain = ?error,
                                connection_id = identity,
                                peer = ?connection.peer_addr(),
                                "Nomad callback connection failed"
                            );
                        }
                    }
                    if let Ok(mut connections) = connections.lock() {
                        connections.remove(&identity);
                    }
                });
                listener_workers
                    .lock()
                    .map_err(|_| io::Error::other("Nomad callback worker lock failed"))?
                    .push(worker);
            }
            Ok(())
        });
        Ok(Self {
            shutdown,
            connections,
            workers,
            listener: Some(listener),
            drain_timeout,
        })
    }

    pub fn check(&mut self) -> io::Result<()> {
        if self
            .listener
            .as_ref()
            .is_some_and(|listener| listener.is_finished())
        {
            let listener = self.listener.take().expect("finished callback listener");
            listener
                .join()
                .map_err(|_| io::Error::other("Nomad callback listener panicked"))??;
            return Err(io::Error::other("Nomad callback listener stopped"));
        }
        Ok(())
    }

    pub fn active_connections(&self) -> io::Result<usize> {
        Ok(self
            .connections
            .lock()
            .map_err(|_| io::Error::other("Nomad callback registry lock failed"))?
            .len())
    }

    pub fn shutdown(&mut self) -> io::Result<()> {
        self.shutdown.store(true, Ordering::Release);
        if let Some(listener) = self.listener.take() {
            listener
                .join()
                .map_err(|_| io::Error::other("Nomad callback listener panicked"))??;
        }
        let deadline = Instant::now()
            .checked_add(self.drain_timeout)
            .ok_or_else(|| io::Error::other("Nomad callback drain timeout is invalid"))?;
        loop {
            let empty = self
                .connections
                .lock()
                .map_err(|_| io::Error::other("Nomad callback registry lock failed"))?
                .is_empty();
            if empty || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        for connection in self
            .connections
            .lock()
            .map_err(|_| io::Error::other("Nomad callback registry lock failed"))?
            .values()
        {
            let _ = connection.shutdown(Shutdown::Both);
        }
        let workers = std::mem::take(
            &mut *self
                .workers
                .lock()
                .map_err(|_| io::Error::other("Nomad callback worker lock failed"))?,
        );
        for worker in workers {
            worker
                .join()
                .map_err(|_| io::Error::other("Nomad callback worker panicked"))?;
        }
        Ok(())
    }
}

impl Drop for NomadCallbackService {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

#[allow(clippy::too_many_arguments)]
pub fn serve_connection(
    connection: &mut TcpStream,
    callback: &NomadCallbackConfig,
    database: &crate::persistence::Database,
    backends: &[NomadBackendConfig],
    gateway_store: &GatewayStoreEndpoint,
    output_retention: std::time::Duration,
    shared_builds: &crate::shared_build::SharedBuildRegistry,
    hook_delivery_store: Option<&crate::store::runtime::GatewayStoreRuntime>,
    object_admission: &crate::service::transfer_limits::ObjectAdmissionState,
    output_hook: Option<&crate::service::output_hook::OutputHook>,
) -> io::Result<()> {
    let namespaces = backends
        .iter()
        .map(|backend| {
            (
                backend.target().name().to_owned(),
                backend.namespace().to_owned(),
            )
        })
        .collect();
    let resolver = CallbackResolver::new(PostgresCallbackExecutionResolver::new(
        database.clone(),
        namespaces,
    )?);
    connection.set_read_timeout(Some(callback.authentication_request_timeout()))?;
    connection.set_write_timeout(Some(callback.authentication_request_timeout()))?;
    let limits = CallbackHttpLimits::new(
        callback.maximum_header_bytes(),
        callback.maximum_body_bytes(),
    );
    let Some(mut socket) = accept_connection(connection, limits)? else {
        return Ok(());
    };
    let body = socket.read_binary()?;
    let authentication = decode_authentication(&body, callback.maximum_body_bytes())?;
    let Some(execution) = resolver.resolve(&authentication)? else {
        tracing::info!(
            event = "nomad.callback.ignored",
            job_id = authentication.job_id,
            "Nomad callback has no active execution"
        );
        return Ok(());
    };
    let backend = backends
        .iter()
        .find(|backend| backend.target().name() == authentication.backend)
        .ok_or_else(|| io::Error::other("Nomad callback backend is unavailable"))?;
    let allocation = crate::nomad::backend::NomadClient::new(backend.clone())?;
    let admitted = match backend.transfer_authentication() {
        NomadTransferAuthentication::WorkloadIdentity {
            issuer,
            verify_issuer,
            jwks_url,
            audience,
            ca_certificate_file,
        } => {
            let verifier = WorkloadIdentityVerifier::new(WorkloadIdentityPolicy {
                issuer: issuer.clone(),
                verify_issuer: *verify_issuer,
                jwks_url: jwks_url.clone(),
                audience: audience.clone(),
                namespace: backend.namespace().to_owned(),
                job_id: authentication.job_id.clone(),
                task: "build".to_owned(),
                ca_certificate_file: ca_certificate_file.clone(),
                request_timeout: callback.authentication_request_timeout(),
                maximum_jwks_bytes: callback.maximum_jwks_bytes(),
                clock_skew: backend.transfer_limits().clock_skew(),
            })?;
            CallbackAdmission::new(
                verifier,
                allocation,
                backend.transfer_limits().maximum_frame_metadata_bytes(),
            )
            .admit(
                &body,
                "POST",
                callback_path(callback.public_url())?,
                SystemTime::now(),
            )?
        }
        NomadTransferAuthentication::Hmac {
            key_id,
            secret_file,
        } => {
            let secret = std::fs::read(secret_file).map_err(|error| {
                super::diagnostics::failure("Nomad callback secret could not be read", error)
            })?;
            let verifier = HmacCallbackVerifier::new(HmacVerificationPolicy {
                key_id: key_id.clone(),
                secret,
                backend: authentication.backend.clone(),
                namespace: backend.namespace().to_owned(),
                job_id: authentication.job_id.clone(),
                shared_build_digest: authentication.shared_build_digest.clone(),
                task: "build".to_owned(),
                clock_skew: backend.transfer_limits().clock_skew(),
                nonce_retention: backend.transfer_limits().nonce_retention(),
                maximum_retained_nonces: callback.maximum_retained_nonces(),
            })?;
            let replay =
                PostgresReplayAuthority::new(database.clone(), callback.maximum_retained_nonces())?;
            CallbackAdmission::with_replay(
                verifier,
                allocation,
                replay,
                backend.transfer_limits().maximum_frame_metadata_bytes(),
            )
            .admit(
                &body,
                "POST",
                callback_path(callback.public_url())?,
                SystemTime::now(),
            )?
        }
    };
    if !execution.matches(&authentication) {
        return Err(io::Error::other(
            "Nomad callback execution identity is inconsistent",
        ));
    }
    if socket.trace_context().trace_id() != execution.trace_context().trace_id() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Nomad callback trace context is inconsistent",
        ));
    }
    let callback_span = tracing::info_span!("nomad.callback.execution");
    socket.trace_context().set_parent(&callback_span);
    let _callback_entered = callback_span.enter();
    let derivation_path = execution
        .derivation_path()
        .ok_or_else(|| io::Error::other("Nomad callback derivation identity is unavailable"))?;
    let attempt_id = execution
        .attempt_id()
        .ok_or_else(|| io::Error::other("Nomad callback attempt identity is unavailable"))?;
    if let Some(location) = admitted.producer_location() {
        crate::persistence::record_attempt_producer_location(
            database,
            derivation_path,
            attempt_id,
            location,
        )?;
    }
    let build_request = execution
        .build_request()
        .ok_or_else(|| io::Error::other("Nomad callback build specification is unavailable"))?;
    let limits = backend.transfer_limits();
    tracing::info!(
        event = "nomad.build.connected",
        derivation_path,
        backend = authentication.backend,
        job_id = authentication.job_id,
        allocation_id = authentication.allocation_id,
        namespace = backend.namespace(),
        task = authentication.task,
        maximum_manifest_paths = limits.maximum_manifest_paths(),
        maximum_manifest_bytes = limits.maximum_manifest_bytes(),
        maximum_frame_metadata_bytes = limits.maximum_frame_metadata_bytes(),
        stream_buffer_bytes = limits.stream_buffer_bytes(),
        "Nomad build callback connected"
    );
    socket.set_maximum_message_bytes((limits.maximum_manifest_bytes() as usize).max(
        limits.maximum_frame_metadata_bytes()
            + maximum_encoded_chunk(limits.stream_buffer_bytes())
            + 16,
    ));
    let connection_deadline = phase_deadline(
        Instant::now(),
        limits.maximum_connection_lifetime(),
        "Nomad connection lifetime is invalid",
    )?;
    let setup_deadline = phase_deadline(
        Instant::now(),
        limits.setup_timeout(),
        "Nomad setup timeout is invalid",
    )?;
    let keepalive_interval = limits.transfer_idle_timeout() / 2;
    socket.configure_keepalive(keepalive_interval, connection_deadline);
    socket
        .inner_mut()
        .set_read_timeout(Some(keepalive_interval))?;
    socket
        .inner_mut()
        .set_write_timeout(Some(limits.transfer_idle_timeout()))?;
    let mut closure = GatewayStoreClosureBackend::new(gateway_store.clone());
    let retained = shared_builds.input_closure(
        build_request,
        &authentication.backend,
        &authentication.job_id,
        attempt_id,
    );
    let offer =
        super::callback::decode_compression_offer(&body, limits.maximum_frame_metadata_bytes())?;
    let compression = backend.transfer_compression().select(offer);
    let mut manifest = input_manifest(
        build_request,
        &mut closure,
        retained.as_deref().map(Vec::as_slice),
    )?;
    refresh_input_signatures(&mut manifest, gateway_store)?;
    manifest.build.output_substitution = execution.output_substitution();
    tracing::debug!(
        event = "nomad.callback.manifest.prepared",
        backend = authentication.backend,
        job_id = authentication.job_id,
        allocation_id = authentication.allocation_id,
        path_count = manifest.paths.len(),
        output_count = manifest.outputs.len(),
        "Nomad callback input manifest prepared"
    );
    let mut session = TransferSession::new(
        manifest.clone(),
        limits.maximum_manifest_paths(),
        limits.maximum_input_nar_bytes(),
        limits.maximum_total_input_bytes(),
        limits.maximum_output_nar_bytes(),
        limits.maximum_total_output_bytes(),
        limits.maximum_live_log_chunk_bytes(),
        limits.maximum_frame_metadata_bytes(),
    )?;
    session.set_compression(compression, limits.stream_buffer_bytes())?;
    let frame = Frame::new(
        FrameKind::InputManifest,
        encode_offer(
            &manifest,
            offer.map(|_| compression),
            limits.maximum_manifest_bytes() as usize,
        )?,
        Vec::new(),
    );
    let mut message = Vec::new();
    write_frame(
        &mut message,
        &frame,
        ProtocolLimits::new(limits.maximum_manifest_bytes() as usize, 0),
    )?;
    tracing::debug!(
        event = "nomad.callback.manifest.sending",
        backend = authentication.backend,
        job_id = authentication.job_id,
        allocation_id = authentication.allocation_id,
        message_bytes = message.len(),
        "Nomad callback input manifest sending"
    );
    socket.write_binary(message)?;
    tracing::debug!(
        event = "nomad.callback.manifest.sent",
        backend = authentication.backend,
        job_id = authentication.job_id,
        allocation_id = authentication.allocation_id,
        "Nomad callback input manifest sent"
    );
    ensure_before(setup_deadline, "Nomad transfer setup timed out")?;
    let valid_paths = read_transfer_frame(
        &mut socket,
        ProtocolLimits::new(limits.maximum_frame_metadata_bytes(), 0),
    )?;
    session.accept(Direction::WorkerToGateway, valid_paths)?;
    tracing::debug!(
        event = "nomad.callback.manifest.accepted",
        backend = authentication.backend,
        job_id = authentication.job_id,
        allocation_id = authentication.allocation_id,
        "Nomad callback input manifest accepted"
    );
    ensure_before(setup_deadline, "Nomad transfer setup timed out")?;
    let request_frame = read_transfer_frame(
        &mut socket,
        ProtocolLimits::new(limits.maximum_frame_metadata_bytes(), 0),
    )?;
    let requested: PathSet = decode_metadata(
        request_frame.metadata(),
        limits.maximum_frame_metadata_bytes(),
    )?;
    session.accept(Direction::WorkerToGateway, request_frame)?;
    tracing::debug!(
        event = "nomad.callback.inputs.requested",
        backend = authentication.backend,
        job_id = authentication.job_id,
        allocation_id = authentication.allocation_id,
        requested_path_count = requested.paths.len(),
        "Nomad callback inputs requested"
    );
    stream_requested_inputs(
        &mut socket,
        &mut session,
        &manifest,
        &requested,
        gateway_store,
        limits,
        (setup_deadline, object_admission),
    )?;
    tracing::debug!(
        event = "nomad.callback.output_collection.started",
        backend = authentication.backend,
        job_id = authentication.job_id,
        allocation_id = authentication.allocation_id,
        expected_output_count = build_request.expected_outputs().len(),
        "Nomad callback output collection started"
    );
    let outcome = match receive_build_outputs(
        &mut socket,
        &mut session,
        database,
        derivation_path,
        build_request,
        gateway_store,
        limits,
        connection_deadline,
        shared_builds,
        &build_request.shared_build_key(),
        attempt_id,
        object_admission,
    ) {
        Ok(outcome) => outcome,
        Err(error) => {
            let lock = crate::shared_build::completion::finalization_lock(derivation_path);
            let _guard = lock.lock().unwrap_or_else(|p| p.into_inner());
            let _ = crate::persistence::complete_shared_build_execution(
                database,
                derivation_path,
                attempt_id,
                Some("nomad-transfer-failure"),
                &serde_json::json!({"stage": "output-collection"}),
                output_retention,
            );
            return Err(error);
        }
    };
    log_output_collection_outcome(
        &authentication.backend,
        &authentication.job_id,
        &authentication.allocation_id,
        build_request.expected_outputs().len(),
        &outcome,
    );
    let lock = crate::shared_build::completion::finalization_lock(derivation_path);
    let _guard = lock.lock().unwrap_or_else(|p| p.into_inner());
    let build = crate::shared_build::completion::read_finalizing_attempt(
        database,
        derivation_path,
        Some(attempt_id),
    )?;
    if matches!(
        build.state,
        crate::persistence::SharedBuildState::Succeeded
            | crate::persistence::SharedBuildState::Failed
    ) {
        return Ok(());
    }
    if let BuildCollectionOutcome::Failed {
        diagnostic,
        nix_failure,
    } = outcome
    {
        crate::persistence::complete_shared_build_execution(
            database,
            derivation_path,
            attempt_id,
            Some("nomad-build-failure"),
            &serde_json::json!({"diagnostic": diagnostic, "nix_failure": nix_failure}),
            output_retention,
        )
        .map_err(|_| io::Error::other("Nomad shared build failure completion failed"))?;
        return Ok(());
    }
    use crate::shared_build::recovery::SharedBuildOutputStore;
    let runtime = hook_delivery_store
        .ok_or_else(|| io::Error::other("Nomad output retention is unavailable"))?;
    let mut outputs =
        crate::shared_build::recovery::GatewaySharedBuildOutputStore::new(gateway_store.clone())
            .hook_delivery_retention(runtime.retention()?);
    outputs.validate_outputs(build_request)?;
    if crate::persistence::read_provisional_prerequisites(database, derivation_path)
        .map_err(io::Error::other)?
        != crate::persistence::PrerequisiteState::Succeeded
    {
        crate::persistence::defer_shared_build_success(
            database,
            derivation_path,
            &serde_json::json!({
                "status": if matches!(outcome, BuildCollectionOutcome::AlreadyValid) { "already-valid" } else { "built" },
                "outputs": build_request.expected_outputs().iter().map(|(name, path)| serde_json::json!({
                    "name": String::from_utf8_lossy(name), "path": String::from_utf8_lossy(path),
                })).collect::<Vec<_>>(),
            }),
        ).map_err(io::Error::other)?;
        return Ok(());
    }
    outputs.retain_outputs(database, &build, output_retention)?;
    if let Some(hook) = output_hook
        && hook.run(&build.expected_outputs).is_err()
    {
        crate::persistence::complete_shared_build_execution(
            database,
            derivation_path,
            attempt_id,
            Some("output-hook-failure"),
            &serde_json::json!({"stage": "output-hook"}),
            output_retention,
        )
        .map_err(io::Error::other)?;
        outputs.discard_outputs(database, &build)?;
        return Ok(());
    }
    if let Err(error) = outputs.protect_hook_delivery(database, &build) {
        if let Err(completion_error) = crate::persistence::complete_shared_build_execution(
            database,
            derivation_path,
            attempt_id,
            Some("output-retention-failure"),
            &serde_json::json!({"stage": "hook-delivery"}),
            output_retention,
        ) {
            tracing::warn!(
                event = "nomad.callback.failure_completion_failed",
                derivation_path,
                attempt_id,
                error = %completion_error,
                "Nomad output protection failure could not be durably completed"
            );
        }
        // Failed attempts make partial hook roots eligible for maintenance. Do not
        // wait on the same retention lock again before the backend sees failure.
        return Err(error);
    }
    crate::persistence::complete_shared_build_execution(
        database,
        derivation_path,
        attempt_id,
        None,
        &serde_json::json!({
            "status": if matches!(outcome, BuildCollectionOutcome::AlreadyValid) { "already-valid" } else { "built" },
            "outputs": build_request.expected_outputs().iter().map(|(name, path)| {
                serde_json::json!({
                    "name": String::from_utf8_lossy(name),
                    "path": String::from_utf8_lossy(path),
                })
            }).collect::<Vec<_>>(),
            "backend": authentication.backend,
            "execution_id": authentication.job_id,
        }),
        output_retention,
    )
    .map_err(|_| io::Error::other("Nomad shared build completion failed"))?;
    Ok(())
}

fn read_transfer_frame<S: io::Read + io::Write>(
    socket: &mut crate::nomad::callback_http::CallbackSocket<S>,
    limits: ProtocolLimits,
) -> io::Result<Frame> {
    let started = Instant::now();
    let body = socket.read_binary()?;
    let mut input = body.as_slice();
    let frame = read_frame(&mut input, limits)?;
    if !input.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Nomad transfer message contains trailing bytes",
        ));
    }
    tracing::trace!(
        event = "nomad.callback.frame.received",
        frame_kind = ?frame.kind(),
        metadata_bytes = frame.metadata().len(),
        payload_bytes = frame.payload().len(),
        message_bytes = body.len(),
        duration_ms = started.elapsed().as_millis(),
        "Nomad callback frame received"
    );
    Ok(frame)
}

enum BuildCollectionOutcome {
    Built,
    AlreadyValid,
    Failed {
        diagnostic: Option<String>,
        nix_failure: Option<crate::backend::BuildFailure>,
    },
}

struct OutputCollectionDeadline {
    connection_deadline: Instant,
    timeout: Duration,
    transfer_deadline: Option<Instant>,
}

impl OutputCollectionDeadline {
    fn new(connection_deadline: Instant, timeout: Duration) -> Self {
        Self {
            connection_deadline,
            timeout,
            transfer_deadline: None,
        }
    }

    fn start(&mut self) -> io::Result<()> {
        if self.transfer_deadline.is_none() {
            self.transfer_deadline = Some(
                phase_deadline(
                    Instant::now(),
                    self.timeout,
                    "Nomad output collection timeout is invalid",
                )?
                .min(self.connection_deadline),
            );
        }
        Ok(())
    }

    fn ensure_active(&self) -> io::Result<()> {
        ensure_before(
            self.connection_deadline,
            "Nomad connection lifetime exceeded",
        )?;
        if let Some(deadline) = self.transfer_deadline {
            ensure_before(deadline, "Nomad output collection timed out")?;
        }
        Ok(())
    }
}

fn log_output_collection_outcome(
    backend: &str,
    job_id: &str,
    allocation_id: &str,
    expected_output_count: usize,
    outcome: &BuildCollectionOutcome,
) {
    match outcome {
        BuildCollectionOutcome::Built | BuildCollectionOutcome::AlreadyValid => tracing::info!(
            event = "nomad.callback.output_collection.completed",
            backend,
            job_id,
            allocation_id,
            result = "succeeded",
            expected_output_count,
            "Nomad callback output collection completed"
        ),
        BuildCollectionOutcome::Failed { diagnostic, .. } => tracing::warn!(
            event = "nomad.callback.output_collection.completed",
            backend,
            job_id,
            allocation_id,
            result = "failed",
            expected_output_count,
            diagnostic = diagnostic.as_deref().unwrap_or("unavailable"),
            "Nomad callback output collection completed"
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn receive_build_outputs<S: io::Read + io::Write>(
    socket: &mut crate::nomad::callback_http::CallbackSocket<S>,
    session: &mut TransferSession,
    database: &crate::persistence::Database,
    derivation_path: &str,
    build_request: &crate::build::BuildRequest,
    gateway_store: &GatewayStoreEndpoint,
    limits: crate::service::config::NomadTransferLimits,
    connection_deadline: Instant,
    shared_builds: &crate::shared_build::SharedBuildRegistry,
    shared_build_key: &str,
    attempt_id: i64,
    object_admission: &crate::service::transfer_limits::ObjectAdmissionState,
) -> io::Result<BuildCollectionOutcome> {
    let span = tracing::info_span!("nomad.gateway.build_and_collect");
    let _entered = span.enter();
    let mut current: Option<OutputImport> = None;
    let capture = shared_builds.begin_attempt_logs(database, attempt_id);
    let mut object_permit = None;
    let mut collecting = false;
    let mut _collection = None;
    let mut deadline =
        OutputCollectionDeadline::new(connection_deadline, limits.output_collection_timeout());
    loop {
        deadline.ensure_active()?;
        let frame = read_transfer_frame(
            socket,
            ProtocolLimits::new(
                limits.maximum_frame_metadata_bytes(),
                maximum_encoded_chunk(limits.stream_buffer_bytes()),
            ),
        )?;
        let frame = if frame.kind() == FrameKind::OutputNar {
            session.decode_nar(frame)?
        } else {
            frame
        };
        match frame.kind() {
            FrameKind::BuildStarted => {
                session.accept(Direction::WorkerToGateway, frame)?;
                tracing::info!(
                    event = "nomad.callback.build.started",
                    derivation_path,
                    "worker began daemon build request"
                );
            }
            FrameKind::LogChunk => {
                session.accept(Direction::WorkerToGateway, frame.clone())?;
                tracing::debug!(
                    event = "server.build.output",
                    derivation_path,
                    chunk_bytes = frame.payload().len()
                );
                if let Some(capture) = &capture {
                    capture.push(frame.payload());
                }
                if publish_live_log(shared_builds, shared_build_key, frame.payload()) == 0 {
                    tracing::debug!(
                        event = "nomad.callback.log.unattached",
                        derivation_path,
                        "Nomad callback log had no attached live client"
                    );
                }
            }
            FrameKind::OutputClosure => {
                let paths: Vec<PathManifestEntry> =
                    decode_metadata(frame.metadata(), limits.maximum_frame_metadata_bytes())?;
                session.accept(Direction::WorkerToGateway, frame)?;
                let closure = paths
                    .into_iter()
                    .map(|path| crate::store::closure::ClosurePath {
                        store_path: path.path,
                        nar_hash: path.nar_hash,
                        nar_size: path.nar_size,
                        references: path.references,
                        deriver: path.deriver,
                        content_address: path.content_address,
                    })
                    .collect::<Vec<_>>();
                if build_request.expected_outputs().iter().any(|(_, root)| {
                    !closure
                        .iter()
                        .any(|path| path.store_path.as_bytes() == root)
                }) {
                    return Err(io::Error::other(
                        "worker output closure omits expected output",
                    ));
                }
                shared_builds.record_worker_outputs(shared_build_key, attempt_id, closure)?;
            }
            FrameKind::OutputMetadata => {
                deadline.start()?;
                if current.is_some() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Nomad output NAR transfer is interleaved",
                    ));
                }
                if !collecting {
                    _collection =
                        Some(tracing::info_span!("nomad.gateway.collect_outputs").entered());
                    crate::persistence::collect_shared_build_execution(
                        database,
                        derivation_path,
                        attempt_id,
                    )
                    .map_err(|_| io::Error::other("Nomad output collection transition failed"))?;
                    collecting = true;
                    tracing::info!(
                        event = "nomad.callback.outputs.collecting",
                        derivation_path,
                        expected_output_count = build_request.expected_outputs().len(),
                        "worker output transfer began"
                    );
                }
                let metadata: PathManifestEntry =
                    decode_metadata(frame.metadata(), limits.maximum_frame_metadata_bytes())?;
                validate_output_authority(build_request.output_authorities(), &metadata)?;
                session.accept(Direction::WorkerToGateway, frame)?;
                object_permit = Some(object_admission.admit_inbound()?);
                let expected_content_address = build_request
                    .output_authorities()
                    .iter()
                    .find(|authority| authority.path() == metadata.path.as_bytes())
                    .and_then(|authority| authority.expected_content_address());
                current = Some(OutputImport::new(
                    gateway_store,
                    metadata,
                    expected_content_address,
                    limits.stream_buffer_bytes(),
                )?);
            }
            FrameKind::OutputNar => {
                let metadata: NarMetadata =
                    decode_metadata(frame.metadata(), limits.maximum_frame_metadata_bytes())?;
                let import = current.as_mut().ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Nomad output NAR has no metadata",
                    )
                })?;
                import.receive(&metadata, frame.payload(), object_admission.rates())?;
                session.accept(Direction::WorkerToGateway, frame)?;
                if metadata.final_chunk {
                    let receipt = import.finish()?;
                    let receipt_frame = Frame::new(
                        FrameKind::OutputReceipt,
                        encode_metadata(&receipt, limits.maximum_frame_metadata_bytes())?,
                        Vec::new(),
                    );
                    session.accept(Direction::GatewayToWorker, receipt_frame.clone())?;
                    write_transfer_frame(socket, &receipt_frame, limits, 0)?;
                    current = None;
                    drop(object_permit.take());
                }
            }
            FrameKind::BuildResult => {
                if current.is_some() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Nomad build completed during output transfer",
                    ));
                }
                let result: BuildResultMetadata =
                    decode_metadata(frame.metadata(), limits.maximum_frame_metadata_bytes())?;
                if result.nix_failure.as_ref().is_some_and(|failure| {
                    failure.message.len() > limits.maximum_diagnostic_bytes()
                }) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Nomad build diagnostic exceeds limit",
                    ));
                }
                session.accept(Direction::WorkerToGateway, frame)?;
                if let Some(capture) = capture {
                    capture.finish();
                }
                if result.outcome == BuildOutcome::Failed {
                    return Ok(BuildCollectionOutcome::Failed {
                        diagnostic: result.diagnostic,
                        nix_failure: result.nix_failure,
                    });
                }
                for (_, path) in build_request.expected_outputs() {
                    let mut store = GatewayStoreConnection::connect(gateway_store)?;
                    if !store.is_valid_path(path)? {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "Nomad output is unavailable in gateway store",
                        ));
                    }
                }
                return Ok(if result.outcome == BuildOutcome::AlreadyValid {
                    BuildCollectionOutcome::AlreadyValid
                } else {
                    BuildCollectionOutcome::Built
                });
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Nomad transfer frame is invalid during build output collection",
                ));
            }
        }
    }
}

fn write_transfer_frame<S: io::Read + io::Write>(
    socket: &mut crate::nomad::callback_http::CallbackSocket<S>,
    frame: &Frame,
    limits: crate::service::config::NomadTransferLimits,
    maximum_payload_bytes: usize,
) -> io::Result<()> {
    let started = Instant::now();
    let mut message = Vec::new();
    write_frame(
        &mut message,
        frame,
        ProtocolLimits::new(limits.maximum_frame_metadata_bytes(), maximum_payload_bytes),
    )?;
    let message_bytes = message.len();
    let result = socket.write_binary(message);
    tracing::trace!(
        event = "nomad.callback.frame.sent",
        frame_kind = ?frame.kind(),
        metadata_bytes = frame.metadata().len(),
        payload_bytes = frame.payload().len(),
        message_bytes,
        result = if result.is_ok() { "succeeded" } else { "failed" },
        duration_ms = started.elapsed().as_millis(),
        "Nomad callback frame sent"
    );
    result
}

#[derive(Debug, Eq, PartialEq)]
struct InputTransferSummary {
    path_count: usize,
    nar_bytes: u64,
}

fn validate_output_authority(
    authorities: &[crate::build::OutputAuthority],
    metadata: &PathManifestEntry,
) -> io::Result<()> {
    let authority = authorities
        .iter()
        .find(|authority| authority.path() == metadata.path.as_bytes())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "Nomad output authority is unavailable",
            )
        })?;
    if metadata.content_address.is_some()
        && metadata.content_address.as_deref() != authority.expected_content_address().as_deref()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Nomad output content address mismatch",
        ));
    }
    Ok(())
}

#[derive(Debug)]
struct RequestedInputs<'a> {
    entries: Vec<&'a PathManifestEntry>,
    summary: InputTransferSummary,
    manifest_visits: usize,
}

fn select_requested_inputs<'a>(
    manifest_paths: &'a [PathManifestEntry],
    requested: &PathSet,
) -> io::Result<RequestedInputs<'a>> {
    let span = tracing::debug_span!(
        "nomad.gateway.select_inputs",
        manifest_path_count = manifest_paths.len(),
        requested_path_count = requested.paths.len()
    );
    let _entered = span.enter();
    let mut by_path = std::collections::BTreeMap::new();
    let mut manifest_visits = 0;
    for entry in manifest_paths {
        manifest_visits += 1;
        by_path.entry(entry.path.as_str()).or_insert(entry);
    }
    let mut nar_bytes = 0_u64;
    let mut entries = Vec::with_capacity(requested.paths.len());
    for requested_path in &requested.paths {
        let entry = *by_path
            .get(requested_path.as_str())
            .ok_or_else(|| io::Error::other("Nomad input request is not admitted"))?;
        nar_bytes = nar_bytes
            .checked_add(entry.nar_size)
            .ok_or_else(|| io::Error::other("Nomad input transfer size overflows"))?;
        entries.push(entry);
    }
    Ok(RequestedInputs {
        entries,
        summary: InputTransferSummary {
            path_count: requested.paths.len(),
            nar_bytes,
        },
        manifest_visits,
    })
}

fn stream_requested_inputs<S: io::Read + io::Write>(
    socket: &mut crate::nomad::callback_http::CallbackSocket<S>,
    session: &mut TransferSession,
    manifest: &InputManifest,
    requested: &PathSet,
    gateway_store: &GatewayStoreEndpoint,
    limits: crate::service::config::NomadTransferLimits,
    admission: (
        Instant,
        &crate::service::transfer_limits::ObjectAdmissionState,
    ),
) -> io::Result<()> {
    let (connection_deadline, object_admission) = admission;
    let span = tracing::info_span!("nomad.gateway.export_inputs");
    let _entered = span.enter();
    let selected = select_requested_inputs(&manifest.paths, requested)?;
    let summary = &selected.summary;
    tracing::debug!(
        event = "nomad.callback.input_selection.completed",
        manifest_visits = selected.manifest_visits,
        requested_path_count = summary.path_count
    );
    let started = Instant::now();
    tracing::info!(
        event = "nomad.callback.input_transfer.started",
        manifest_path_count = manifest.paths.len(),
        requested_path_count = summary.path_count,
        requested_nar_bytes = summary.nar_bytes,
        "Nomad callback input transfer started"
    );
    let mut store = GatewayStoreConnection::connect(gateway_store)?;
    for entry in selected.entries {
        let _permit = object_admission.admit_outbound()?;
        ensure_before(connection_deadline, "Nomad transfer setup timed out")?;
        let started = Instant::now();
        crate::service::metrics::transfer_started("outbound", "build_input", "nomad_callback");
        let result = (|| {
            let mut sink = InputNarSink {
                socket,
                session,
                entry,
                offset: 0,
                chunk: Vec::with_capacity(limits.stream_buffer_bytes()),
                maximum_metadata_bytes: limits.maximum_frame_metadata_bytes(),
                failure_stage: None,
            };
            let mut rated = crate::service::transfer_limits::RateWriter::new(
                &mut sink,
                object_admission.rates(),
                false,
            );
            if let Err(error) =
                store.nar_from_path(entry.path.as_bytes(), entry.nar_size, &mut rated)
            {
                tracing::warn!(
                    event = "nomad.callback.input_nar.failed",
                    path = entry.path,
                    nar_size = entry.nar_size,
                    stage = ?sink.failure_stage,
                    "Nomad callback input NAR transfer failed"
                );
                return Err(error);
            }
            sink.finish()
        })();
        match &result {
            Ok(()) => crate::service::metrics::transfer_finished(
                "outbound",
                "build_input",
                "nomad_callback",
                entry.nar_size,
                started.elapsed(),
            ),
            Err(error) => crate::service::metrics::transfer_failed(
                "outbound",
                "build_input",
                "nomad_callback",
                crate::service::metrics::io_failure_class(error),
                started.elapsed(),
            ),
        }
        result?;
    }
    tracing::info!(
        event = "nomad.callback.input_transfer.completed",
        transferred_path_count = summary.path_count,
        transferred_nar_bytes = summary.nar_bytes,
        duration_milliseconds = started.elapsed().as_millis(),
        "Nomad callback input transfer completed"
    );
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum InputNarSinkFailureStage {
    Metadata,
    Offset,
    Session,
    Frame,
    MessageLimit,
    WebSocket,
}

struct InputNarSink<'a, S: io::Read + io::Write> {
    socket: &'a mut crate::nomad::callback_http::CallbackSocket<S>,
    session: &'a mut TransferSession,
    entry: &'a PathManifestEntry,
    offset: u64,
    chunk: Vec<u8>,
    maximum_metadata_bytes: usize,
    failure_stage: Option<InputNarSinkFailureStage>,
}

impl<S: io::Read + io::Write> InputNarSink<'_, S> {
    fn send_chunk(&mut self, final_chunk: bool) -> io::Result<()> {
        if self.chunk.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Nomad input NAR chunk is empty",
            ));
        }
        let metadata = NarMetadata {
            path: self.entry.path.clone(),
            nar_hash: self.entry.nar_hash.clone(),
            nar_size: self.entry.nar_size,
            offset: self.offset,
            final_chunk,
        };
        let frame = Frame::new(
            FrameKind::InputNar,
            encode_metadata(&metadata, self.maximum_metadata_bytes).map_err(|_| {
                self.failure_stage = Some(InputNarSinkFailureStage::Metadata);
                io::Error::other("Nomad input NAR metadata encoding failed")
            })?,
            take_chunk(&mut self.chunk),
        );
        self.offset = self
            .offset
            .checked_add(frame.payload().len() as u64)
            .ok_or_else(|| {
                self.failure_stage = Some(InputNarSinkFailureStage::Offset);
                io::Error::other("Nomad input NAR offset overflow")
            })?;
        self.session
            .accept(Direction::GatewayToWorker, frame.clone())
            .map_err(|_| {
                self.failure_stage = Some(InputNarSinkFailureStage::Session);
                io::Error::other("Nomad input NAR session validation failed")
            })?;
        let frame = self.session.encode_nar(frame)?;
        let mut message = Vec::new();
        write_frame(
            &mut message,
            &frame,
            ProtocolLimits::new(self.maximum_metadata_bytes, frame.payload().len()),
        )
        .map_err(|_| {
            self.failure_stage = Some(InputNarSinkFailureStage::Frame);
            io::Error::other("Nomad input NAR frame encoding failed")
        })?;
        self.socket.write_binary(message).map_err(|error| {
            if error.to_string() == "Nomad WebSocket message exceeds limit" {
                self.failure_stage = Some(InputNarSinkFailureStage::MessageLimit);
                io::Error::other("Nomad input NAR message exceeds limit")
            } else {
                self.failure_stage = Some(InputNarSinkFailureStage::WebSocket);
                io::Error::other("Nomad input NAR WebSocket send failed")
            }
        })
    }

    fn finish(&mut self) -> io::Result<()> {
        if self.offset + self.chunk.len() as u64 != self.entry.nar_size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Nomad input NAR length is invalid",
            ));
        }
        self.send_chunk(true)
    }
}

impl<S: io::Read + io::Write> io::Write for InputNarSink<'_, S> {
    fn write(&mut self, mut input: &[u8]) -> io::Result<usize> {
        let input_length = input.len();
        while !input.is_empty() {
            let capacity = self.chunk.capacity() - self.chunk.len();
            let copied = capacity.min(input.len());
            self.chunk.extend_from_slice(&input[..copied]);
            input = &input[copied..];
            if self.chunk.len() == self.chunk.capacity()
                && self.offset + (self.chunk.len() as u64) < self.entry.nar_size
            {
                self.send_chunk(false)?;
            }
        }
        Ok(input_length)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn take_chunk(chunk: &mut Vec<u8>) -> Vec<u8> {
    let capacity = chunk.capacity();
    std::mem::replace(chunk, Vec::with_capacity(capacity))
}

fn publish_live_log(
    shared_builds: &crate::shared_build::SharedBuildRegistry,
    shared_build_key: &str,
    payload: &[u8],
) -> usize {
    shared_builds.publish_log(shared_build_key, payload)
}

fn phase_deadline(started: Instant, timeout: Duration, error: &str) -> io::Result<Instant> {
    started
        .checked_add(timeout)
        .ok_or_else(|| io::Error::other(error))
}

fn ensure_before(deadline: Instant, error: &str) -> io::Result<()> {
    if Instant::now() >= deadline {
        return Err(io::Error::new(io::ErrorKind::TimedOut, error));
    }
    Ok(())
}

struct OutputImport {
    metadata: PathManifestEntry,
    expected_content_address: Option<String>,
    store: GatewayStoreConnection,
    temporary: tempfile::SpooledTempFile,
    _disk_reservation: crate::service::disk_reserve::DiskReservation,
    received: u64,
    started: Instant,
    metric_finished: bool,
}

impl OutputImport {
    fn new(
        endpoint: &GatewayStoreEndpoint,
        metadata: PathManifestEntry,
        expected_content_address: Option<String>,
        memory_bytes: usize,
    ) -> io::Result<Self> {
        crate::service::metrics::transfer_started("inbound", "build_output", "nomad_callback");
        let started = Instant::now();
        let result = (|| {
            let reservation = crate::service::disk_reserve::DiskReserve::from_environment()?
                .reserve_transfer(
                    &crate::service::disk_reserve::OsDiskReserveProbe,
                    &crate::service::disk_reserve::gateway_store_directory()?,
                    &std::env::temp_dir(),
                    metadata.nar_size,
                )
                .map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::StorageFull,
                        "Nomad output disk reserve rejected",
                    )
                })?;
            Ok(Self {
                metadata,
                expected_content_address,
                store: GatewayStoreConnection::connect(endpoint)?,
                temporary: tempfile::SpooledTempFile::new(memory_bytes),
                _disk_reservation: reservation,
                received: 0,
                started,
                metric_finished: false,
            })
        })();
        if let Err(error) = &result {
            crate::service::metrics::transfer_failed(
                "inbound",
                "build_output",
                "nomad_callback",
                crate::service::metrics::io_failure_class(error),
                started.elapsed(),
            );
        }
        result
    }

    fn receive(
        &mut self,
        metadata: &NarMetadata,
        payload: &[u8],
        rates: crate::service::transfer_limits::RateAdmissionState,
    ) -> io::Result<()> {
        if metadata.path != self.metadata.path
            || metadata.nar_hash != self.metadata.nar_hash
            || metadata.nar_size != self.metadata.nar_size
            || metadata.offset != self.received
            || payload.is_empty()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Nomad output NAR chunk is inconsistent",
            ));
        }
        let mut sink =
            crate::service::transfer_limits::RateWriter::new(&mut self.temporary, rates, true);
        io::Write::write_all(&mut sink, payload)?;
        self.received = self
            .received
            .checked_add(payload.len() as u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Nomad output too large"))?;
        Ok(())
    }

    fn finish(&mut self) -> io::Result<OutputReceipt> {
        if self.received != self.metadata.nar_size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Nomad output NAR length is inconsistent",
            ));
        }
        io::Seek::rewind(&mut self.temporary)?;
        let hash = crate::store::export::parse_sha256_hex(&self.metadata.nar_hash)?;
        crate::store::export::validate_output_nar(
            &mut self.temporary,
            hash,
            self.metadata.nar_size,
            self.metadata.content_address.as_deref(),
            self.expected_content_address.as_deref(),
        )?;
        io::Seek::rewind(&mut self.temporary)?;
        let references = self
            .metadata
            .references
            .iter()
            .map(|reference| reference.as_bytes().to_vec())
            .collect::<Vec<_>>();
        let signatures = self
            .metadata
            .signatures
            .iter()
            .map(|value| value.as_bytes().to_vec())
            .collect::<Vec<_>>();
        let info = nix_worker_protocol::AddToStoreNarInfo {
            path: self.metadata.path.as_bytes(),
            deriver: self.metadata.deriver.as_deref().map(str::as_bytes),
            nar_hash_hex: &self.metadata.nar_hash,
            references: &references,
            registration_time: 0,
            nar_size: self.metadata.nar_size,
            ultimate: false,
            signatures: &signatures,
            content_address: self.metadata.content_address.as_deref().map(str::as_bytes),
        };
        self.store
            .add_temporary_root(self.metadata.path.as_bytes())?;
        self.store
            .add_to_store_nar(&info, &mut self.temporary, false, true)?;
        if !self.store.is_valid_path(self.metadata.path.as_bytes())? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Nomad output import verification failed",
            ));
        }
        self.metric_finished = true;
        crate::service::metrics::transfer_finished(
            "inbound",
            "build_output",
            "nomad_callback",
            self.metadata.nar_size,
            self.started.elapsed(),
        );
        Ok(OutputReceipt {
            path: self.metadata.path.clone(),
            accepted: true,
        })
    }
}

impl Drop for OutputImport {
    fn drop(&mut self) {
        if !self.metric_finished {
            crate::service::metrics::transfer_failed(
                "inbound",
                "build_output",
                "nomad_callback",
                "protocol",
                self.started.elapsed(),
            );
        }
    }
}

fn input_manifest(
    build_request: &crate::build::BuildRequest,
    closure: &mut dyn StoreClosureBackend,
    retained: Option<&[crate::store::closure::ClosurePath]>,
) -> io::Result<InputManifest> {
    build_request.validate_for_execution()?;
    let roots = build_request.input_sources().to_vec();
    let closure_paths = match retained {
        Some(paths) => std::borrow::Cow::Borrowed(paths),
        None => std::borrow::Cow::Owned(closure.input_closure(&roots)?),
    };
    crate::store::closure::validate_input_closure(&roots, &closure_paths, retained.is_some())?;
    let paths = closure_paths
        .iter()
        .map(|path| PathManifestEntry {
            signatures: Vec::new(),
            path: path.store_path.clone(),
            nar_hash: path.nar_hash.clone(),
            nar_size: path.nar_size,
            references: path.references.clone(),
            deriver: path.deriver.clone(),
            content_address: path.content_address.clone(),
        })
        .collect();
    let derivation_path = std::str::from_utf8(build_request.derivation_path())
        .map_err(|_| io::Error::other("Nomad callback derivation path is invalid"))?
        .to_owned();
    let outputs = build_request
        .expected_outputs()
        .iter()
        .map(|(_, path)| {
            std::str::from_utf8(path)
                .map(str::to_owned)
                .map_err(|_| io::Error::other("Nomad callback output path is invalid"))
        })
        .collect::<io::Result<Vec<_>>>()?;
    Ok(InputManifest {
        derivation_path,
        build: BuildSpecification::from(build_request),
        paths,
        outputs,
    })
}

fn refresh_input_signatures(
    manifest: &mut InputManifest,
    gateway: &GatewayStoreEndpoint,
) -> io::Result<()> {
    if manifest.paths.is_empty() {
        return Ok(());
    }
    let mut store = GatewayStoreConnection::connect(gateway)?;
    for path in &mut manifest.paths {
        path.signatures = crate::store::closure::query_input_signatures(
            &mut store,
            &path.path,
            &path.nar_hash,
            path.nar_size,
            &path.references,
        )?
        // Speculative inputs may exist only on the producing worker. They need
        // no gateway transfer; requesting their NAR still fails if absent here.
        .unwrap_or_default()
        .into_iter()
        .map(|signature| {
            String::from_utf8(signature)
                .map_err(|_| io::Error::other("gateway input signature is invalid"))
        })
        .collect::<io::Result<Vec<_>>>()?;
    }
    Ok(())
}

fn callback_path(public_url: &str) -> io::Result<&str> {
    let scheme = public_url
        .find("://")
        .ok_or_else(|| io::Error::other("Nomad callback URL is invalid"))?;
    let authority = &public_url[scheme + 3..];
    Ok(authority
        .find('/')
        .map_or("/", |offset| &authority[offset..]))
}

struct ConnectionPermit {
    active: Arc<Mutex<usize>>,
}

impl ConnectionPermit {
    fn acquire(active: Arc<Mutex<usize>>, maximum: usize) -> Option<Self> {
        let mut count = active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if *count >= maximum {
            return None;
        }
        *count += 1;
        drop(count);
        Some(Self { active })
    }
}

impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        let mut count = self
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *count = count.saturating_sub(1);
    }
}

#[cfg(test)]
#[path = "callback_service/input_signature_tests.rs"]
mod input_signature_tests;

#[cfg(test)]
mod tests {
    use super::{
        InputTransferSummary, OutputCollectionDeadline, ensure_before, phase_deadline,
        publish_live_log, select_requested_inputs, take_chunk,
    };
    use crate::nomad::protocol::{PathManifestEntry, PathSet};
    use std::fmt;
    use std::io;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    use tracing::field::{Field, Visit};
    use tracing_subscriber::layer::{Context, Layer};
    use tracing_subscriber::prelude::*;

    #[test]
    fn worker_output_receipt_verifies_missing_content_address() {
        let Ok(uri) = std::env::var("TELCHAR_WORKER_TEST_STORE_URI") else {
            let output = std::process::Command::new("bash")
                .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/worker-store.sh"))
                .args([std::env::current_exe().unwrap().as_os_str(), std::ffi::OsStr::new("--exact"), std::ffi::OsStr::new("nomad::callback_service::tests::worker_output_receipt_verifies_missing_content_address")])
                .output().unwrap();
            assert!(output.status.success(), "{output:?}");
            assert!(output.stderr.is_empty(), "{output:?}");
            return;
        };
        let endpoint = crate::store::daemon::GatewayStoreEndpoint::parse(&uri).unwrap();
        let mut nar = Vec::new();
        for word in [
            b"nix-archive-1".as_slice(),
            b"(",
            b"type",
            b"regular",
            b"contents",
            b"",
            b")",
        ] {
            nar.extend_from_slice(&(word.len() as u64).to_le_bytes());
            nar.extend_from_slice(word);
            nar.resize(nar.len().next_multiple_of(8), 0);
        }
        use sha2::Digest;
        let hash = sha2::Sha256::digest(&nar)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let expected = "fixed:sha256:0mdqa9w1p6cmli6976v4wi0sw9r4p5prkj7lzfd1877wk11c9c73";
        for (wrong, codec) in [
            (
                true,
                crate::nomad::transfer_codec::TransferCompression::Zstd,
            ),
            (
                false,
                crate::nomad::transfer_codec::TransferCompression::Zstd,
            ),
            (
                false,
                crate::nomad::transfer_codec::TransferCompression::None,
            ),
        ] {
            let metadata = PathManifestEntry {
                signatures: {
                    use base64::Engine;
                    vec![
                        format!(
                            "builder.test-1:{}",
                            base64::engine::general_purpose::STANDARD.encode([0; 64])
                        ),
                        format!(
                            "gateway.test-1:{}",
                            base64::engine::general_purpose::STANDARD.encode([1; 64])
                        ),
                    ]
                },
                path: format!(
                    "/nix/store/{}-callback-output",
                    if wrong {
                        "c".repeat(32)
                    } else {
                        "d".repeat(32)
                    }
                ),
                nar_hash: hash.clone(),
                nar_size: nar.len() as u64,
                references: vec![],
                deriver: None,
                content_address: None,
            };
            let mut import = super::OutputImport::new(
                &endpoint,
                metadata.clone(),
                Some(
                    if wrong {
                        "fixed:sha256:wrong"
                    } else {
                        expected
                    }
                    .into(),
                ),
                4096,
            )
            .unwrap();
            let mut encoder = crate::nomad::transfer_codec::NarEncoder::new(codec).unwrap();
            let mut decoder = crate::nomad::transfer_codec::NarDecoder::new(codec, 4096).unwrap();
            let raw_metadata = crate::nomad::protocol::NarMetadata {
                path: metadata.path.clone(),
                nar_hash: metadata.nar_hash.clone(),
                nar_size: metadata.nar_size,
                offset: 0,
                final_chunk: true,
            };
            let frame = crate::nomad::protocol::Frame::new(
                crate::nomad::protocol::FrameKind::OutputNar,
                crate::nomad::protocol::encode_metadata(&raw_metadata, 4096).unwrap(),
                nar.clone(),
            );
            let wire = encoder.encode(frame, 4096).unwrap();
            let raw = decoder.decode(wire, 4096).unwrap();
            import
                .receive(
                    &raw_metadata,
                    raw.payload(),
                    crate::service::transfer_limits::RateAdmissionState::new(
                        &crate::service::transfer_limits::TransferLimits::default(),
                    ),
                )
                .unwrap();
            let result = import.finish();
            let mut store =
                crate::store::daemon::GatewayStoreConnection::connect(&endpoint).unwrap();
            if wrong {
                assert_eq!(
                    result.unwrap_err().to_string(),
                    "build output content address mismatch"
                );
                assert!(!store.is_valid_path(metadata.path.as_bytes()).unwrap());
            } else {
                assert!(result.unwrap().accepted);
                assert!(store.is_valid_path(metadata.path.as_bytes()).unwrap());
                let registered = store
                    .query_path_info(metadata.path.as_bytes())
                    .unwrap()
                    .unwrap();
                let mut signatures = registered.signatures().to_vec();
                signatures.sort();
                assert_eq!(
                    signatures,
                    metadata
                        .signatures
                        .iter()
                        .map(|value| value.as_bytes().to_vec())
                        .collect::<Vec<_>>()
                );
            }
        }
    }

    #[test]
    fn worker_output_content_address_must_match_admitted_authority() {
        let path = "/nix/store/11111111111111111111111111111111-output";
        let authority: crate::build::OutputAuthority = serde_json::from_value(serde_json::json!({
            "name": b"out".as_slice(), "path": path.as_bytes(),
            "hash_algorithm": b"r:sha256".as_slice(), "hash": vec![b'0'; 64],
        }))
        .unwrap();
        let mut metadata = PathManifestEntry {
            signatures: Vec::new(),
            path: path.into(),
            nar_hash: "0".repeat(64),
            nar_size: 128,
            references: Vec::new(),
            deriver: None,
            content_address: None,
        };
        super::validate_output_authority(std::slice::from_ref(&authority), &metadata).unwrap();
        metadata.content_address = authority.expected_content_address();
        super::validate_output_authority(std::slice::from_ref(&authority), &metadata).unwrap();
        metadata.path = "/nix/store/22222222222222222222222222222222-foreign".into();
        assert!(super::validate_output_authority(&[authority], &metadata).is_err());
    }

    #[test]
    fn listener_failure_closes_admission_and_surfaces_to_supervisor() {
        let shared = Arc::new(crate::shared_build::SharedBuildRegistry::new());
        let listener_shared = Arc::clone(&shared);
        let listener = std::thread::spawn(move || {
            let _availability = super::CallbackAvailability::new(listener_shared);
            Err(io::Error::other("listener failed"))
        });
        while !listener.is_finished() {
            std::thread::yield_now();
        }
        let mut service = super::NomadCallbackService {
            shutdown: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            connections: Arc::new(Mutex::new(std::collections::BTreeMap::new())),
            workers: Arc::new(Mutex::new(Vec::new())),
            listener: Some(listener),
            drain_timeout: Duration::from_millis(10),
        };
        assert!(!shared.callback_available());
        assert!(service.check().is_err());
    }

    #[test]
    fn descriptor_pressure_recovers_or_expires_with_admission_closed() {
        let shared = Arc::new(crate::shared_build::SharedBuildRegistry::new());
        let mut availability = super::CallbackAvailability::new(Arc::clone(&shared));
        let now = Instant::now();
        availability
            .accept_failed(&io::Error::from_raw_os_error(24), now)
            .unwrap();
        assert!(!shared.callback_available());
        availability.accept_ready();
        assert!(shared.callback_available());
        availability
            .accept_failed(&io::Error::from_raw_os_error(24), now)
            .unwrap();
        assert!(
            availability
                .accept_failed(
                    &io::Error::from_raw_os_error(24),
                    now + Duration::from_secs(30)
                )
                .is_err()
        );
        assert!(!shared.callback_available());
        assert!(
            availability
                .accept_failed(
                    &io::Error::new(io::ErrorKind::PermissionDenied, "listener denied"),
                    now
                )
                .is_err()
        );
    }

    #[test]
    fn descriptor_exhaustion_preserves_listener_and_recovers_health() {
        let result = std::process::Command::new("prlimit")
            .args(["--nofile=256:256", "--"])
            .arg(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "nomad::callback_service::tests::health_requests_release_completed_workers",
                "--test-threads=1",
            ])
            .env("TELCHAR_TEST_CALLBACK_DESCRIPTOR_PRESSURE", "1")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
    }

    #[test]
    fn health_requests_release_completed_workers() {
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};

        let directory = tempfile::tempdir().unwrap();
        let secret = directory.path().join("secret");
        std::fs::write(&secret, "callback-secret").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
        let path = directory.path().join("service.toml");
        std::fs::write(
            &path,
            format!(
                r#"route_trivial_local = false

[backends.nomad_callback]
maximum_connections = 2
[[backends.nomad]]
[backends.nomad.primary]
system = "x86_64-linux"
maximum_concurrent_builds = 1
endpoint = "http://127.0.0.1:4646"
namespace = "telchar"
job_name_scope = "telchar"
poll_interval_seconds = 1
runtime_limit_seconds = 60
driver = "raw_exec"
[backends.nomad.primary.driver_config]
command = "/bin/true"
[backends.nomad.primary.resources]
cpu_mhz = 100
memory_mb = 128
disk_mb = 128
[backends.nomad.primary.transfer_authentication]
mode = "hmac"
key_id = "health"
secret_file = "{}"
[backends.nomad.primary.store]
mode = "daemon"
uri = "unix:///missing-worker.sock"
[backends.nomad.primary.transfer_limits]
maximum_manifest_paths = 1
maximum_manifest_bytes = 1024
maximum_input_nar_bytes = 1024
maximum_total_input_bytes = 1024
maximum_output_nar_bytes = 1024
maximum_total_output_bytes = 1024
maximum_frame_metadata_bytes = 1024
stream_buffer_bytes = 1024
maximum_live_log_chunk_bytes = 1024
live_log_queue_bytes = 1024
transfer_idle_timeout_seconds = 60
setup_timeout_seconds = 60
output_collection_timeout_seconds = 60
maximum_connection_lifetime_seconds = 3600
authentication_lifetime_seconds = 60
clock_skew_seconds = 5
nonce_retention_seconds = 120
reconnect_timeout_seconds = 60
maximum_diagnostic_bytes = 1024
"#,
                secret.display()
            ),
        )
        .unwrap();
        let config = crate::service::config::ServiceConfig::load_from_default(&path).unwrap();
        let database = telchar_test_support::postgres::PostgresFixture::start();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let shared = Arc::new(crate::shared_build::SharedBuildRegistry::new());
        let mut service = super::NomadCallbackService::start(
            listener,
            config.nomad_callback().unwrap().clone(),
            crate::persistence::Database::connect(database.url()).unwrap(),
            config.nomad_backends().to_vec(),
            crate::store::daemon::GatewayStoreEndpoint::parse("unix:///missing-gateway.sock")
                .unwrap(),
            Duration::from_secs(60),
            Arc::clone(&shared),
            None,
            crate::service::transfer_limits::ObjectAdmissionState::new(&Default::default()),
            None,
        )
        .unwrap();
        if std::env::var_os("TELCHAR_TEST_CALLBACK_DESCRIPTOR_PRESSURE").is_some() {
            let workers = service.workers.lock().unwrap();
            let mut client = TcpStream::connect(address).unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut files = Vec::new();
            loop {
                match std::fs::File::open("/dev/null") {
                    Ok(file) => files.push(file),
                    Err(error) => {
                        assert_eq!(error.raw_os_error(), Some(libc::EMFILE));
                        break;
                    }
                }
            }
            client
                .write_all(b"GET /healthz HTTP/1.1\r\nHost: gateway\r\nConnection: close\r\n\r\n")
                .unwrap();
            drop(workers);
            let deadline = Instant::now() + Duration::from_secs(5);
            while shared.callback_available() {
                assert!(
                    Instant::now() < deadline,
                    "callback admission remained available under FD exhaustion"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            service.check().unwrap();
            drop(files);
            drop(client);
            let deadline = Instant::now() + Duration::from_secs(5);
            while !shared.callback_available() {
                service.check().unwrap();
                assert!(
                    Instant::now() < deadline,
                    "callback admission did not recover"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        for _ in 0..32 {
            let mut client = TcpStream::connect(address).unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            client
                .write_all(b"GET /healthz HTTP/1.1\r\nHost: gateway\r\nConnection: close\r\n\r\n")
                .unwrap();
            let mut response = String::new();
            client.read_to_string(&mut response).unwrap();
            assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let retained = service.workers.lock().unwrap().len();
            if retained == 0 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "retained {retained} completed callback workers"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(service.active_connections().unwrap(), 0);
        service.shutdown().unwrap();
    }

    #[derive(Clone, Default)]
    struct EventCapture(Arc<Mutex<Vec<(tracing::Level, String)>>>);

    impl<S> Layer<S> for EventCapture
    where
        S: tracing::Subscriber,
    {
        fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
            let mut fields = EventFields::default();
            event.record(&mut fields);
            self.0
                .lock()
                .expect("events lock")
                .push((*event.metadata().level(), fields.0));
        }
    }

    #[derive(Default)]
    struct EventFields(String);

    impl Visit for EventFields {
        fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
            if !self.0.is_empty() {
                self.0.push(' ');
            }
            self.0.push_str(field.name());
            self.0.push('=');
            self.0.push_str(&format!("{value:?}"));
        }
    }

    #[test]
    fn nomad_execute_publishes_retained_inputs_for_later_durable_ordinal() {
        nomad_execute_retained_inputs(true);
    }

    #[test]
    fn nomad_execute_refreshes_retained_inputs_on_infrastructure_retry() {
        nomad_execute_retained_inputs(false);
    }

    fn nomad_execute_retained_inputs(later_ordinal: bool) {
        use crate::backend::retained_input_tests::{metadata, request};
        use crate::backend::{BackendKind, BuildExecution};
        use crate::nomad::backend::{NomadClient, deterministic_job_name_for_attempt};
        use crate::persistence as db;
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::os::unix::fs::PermissionsExt;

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

        let directory = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let config_path = directory.path().join("service.toml");
        let secret = directory.path().join("secret");
        std::fs::write(&secret, "callback-secret").unwrap();
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::write(
            &config_path,
            format!(
                r#"route_trivial_local = false

[[backends.nomad]]
[backends.nomad.nomad]
system = "x86_64-linux"
maximum_concurrent_builds = 1
endpoint = "http://{}"
namespace = "telchar"
job_name_scope = "telchar"
poll_interval_seconds = 1
runtime_limit_seconds = 60
max_retries = 1
driver = "raw_exec"
[backends.nomad.nomad.driver_config]
command = "/bin/true"
[backends.nomad.nomad.resources]
cpu_mhz = 100
memory_mb = 128
disk_mb = 128
[backends.nomad.nomad.transfer_authentication]
mode = "hmac"
key_id = "retained"
secret_file = "{}"
[backends.nomad.nomad.store]
mode = "daemon"
uri = "unix:///missing-worker.sock"
[backends.nomad.nomad.transfer_limits]
maximum_manifest_paths = 8
maximum_manifest_bytes = 4096
maximum_input_nar_bytes = 4096
maximum_total_input_bytes = 4096
maximum_output_nar_bytes = 4096
maximum_total_output_bytes = 4096
maximum_frame_metadata_bytes = 4096
stream_buffer_bytes = 4096
maximum_live_log_chunk_bytes = 4096
live_log_queue_bytes = 4096
transfer_idle_timeout_seconds = 60
setup_timeout_seconds = 60
output_collection_timeout_seconds = 60
maximum_connection_lifetime_seconds = 3600
authentication_lifetime_seconds = 60
clock_skew_seconds = 5
nonce_retention_seconds = 120
reconnect_timeout_seconds = 60
maximum_diagnostic_bytes = 1024
"#,
                listener.local_addr().unwrap(),
                secret.display()
            ),
        )
        .unwrap();
        let config =
            crate::service::config::ServiceConfig::load_with_environment(&config_path, |_| None)
                .unwrap();
        let backend = config.nomad_backends()[0].clone();
        let request = request();
        let key = request.shared_build_key();
        let derivation = std::str::from_utf8(request.derivation_path()).unwrap();
        let first_job = deterministic_job_name_for_attempt(&backend, key.as_bytes(), 1).unwrap();
        let database = telchar_test_support::postgres::PostgresFixture::start();
        db::migrate(database.url()).unwrap();
        let claim = || {
            db::claim_shared_build_with_request(
                database.url(),
                derivation,
                &request.shared_build_digest(),
                "nomad",
                BackendKind::Nomad,
                BackendKind::Nomad.capabilities(),
                Some(&first_job),
                &request
                    .expected_outputs()
                    .iter()
                    .map(|(_, path)| std::str::from_utf8(path).unwrap())
                    .collect::<Vec<_>>(),
                &request,
            )
            .unwrap();
            db::start_shared_build(database.url(), derivation).unwrap();
        };
        claim();
        if later_ordinal {
            // An independent execution of the same derivation has already terminated.
            db::complete_shared_build_failure(
                database.url(),
                derivation,
                "fixture",
                &serde_json::json!({}),
                Duration::from_secs(1),
            )
            .unwrap();
            std::thread::sleep(Duration::from_secs(1));
            claim();
        }
        db::create_build_request(
            database.url(),
            "request",
            derivation,
            "x86_64-linux",
            "audit",
            "quota",
        )
        .unwrap();
        db::create_request_input_leases(
            database.url(),
            "request",
            &[("input".to_owned(), metadata()[0].store_path.clone())],
        )
        .unwrap();
        let initial_attempt = db::read_shared_build_attempt(database.url(), derivation)
            .unwrap()
            .unwrap();
        assert_eq!(initial_attempt.ordinal, if later_ordinal { 2 } else { 1 });
        let mut execution =
            BuildExecution::new("request", &request, Duration::from_secs(10)).unwrap();
        execution.set_target_name("nomad").unwrap();
        execution.set_input_closure(metadata()).unwrap();
        let registry = crate::shared_build::SharedBuildRegistry::new();
        let leader = match registry.acquire(&key) {
            crate::shared_build::SharedBuildAccess::Leader(leader) => leader,
            _ => panic!("must lead"),
        };
        // Seed predecessor/provisional metadata to prove execution replaces it.
        registry
            .retain_input_closure(&execution, &first_job, initial_attempt.attempt_id)
            .unwrap();
        let weak = Arc::downgrade(&execution.retained_input_closure().unwrap());
        std::thread::scope(|scope| {
            let server = scope.spawn(|| {
                let ordinals: &[usize] = if later_ordinal { &[2] } else { &[1, 2] };
                let mut closure = CountingClosure(0);
                for &ordinal in ordinals {
                    let (mut stream, _) = listener.accept().unwrap();
                    stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                    let mut headers = Vec::new();
                    while !headers.ends_with(b"\r\n\r\n") {
                        let mut byte = [0];
                        stream.read_exact(&mut byte).unwrap();
                        headers.push(byte[0]);
                    }
                    let headers = String::from_utf8(headers).unwrap();
                    assert!(headers.starts_with("POST /v1/jobs?namespace=telchar "), "{headers}");
                    let length = headers.lines().find_map(|line| line.to_ascii_lowercase().strip_prefix("content-length: ").map(str::to_owned)).unwrap().parse::<usize>().unwrap();
                    let mut body = vec![0; length];
                    stream.read_exact(&mut body).unwrap();
                    let submitted: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    let job = deterministic_job_name_for_attempt(&backend, key.as_bytes(), ordinal).unwrap();
                    assert_eq!(submitted["Job"]["ID"], job);
                    let attempt = db::read_shared_build_attempt(database.url(), derivation).unwrap().unwrap();
                    assert_eq!(attempt.ordinal, ordinal as i32);
                    assert_eq!(attempt.backend_execution_id.as_deref(), Some(job.as_str()));
                    let retained = registry.input_closure(&request, "nomad", &job, attempt.attempt_id);
                    let manifest = super::input_manifest(&request, &mut closure, retained.as_deref().map(Vec::as_slice)).unwrap();
                    assert_eq!(manifest.paths[0].nar_size, 42);
                    assert_eq!(closure.0, 0, "durable ordinal {ordinal} callback must reuse active metadata");
                    assert!(registry.input_closure(&request, "foreign", &job, attempt.attempt_id).is_none());
                    if ordinal > 1 {
                        assert!(registry.input_closure(&request, "nomad", &first_job, initial_attempt.attempt_id).is_none(), "predecessor/provisional job cannot retrieve successor metadata");
                        assert!(registry.input_closure(&request, "nomad", &job, attempt.attempt_id - 1).is_none(), "stale attempt cannot retrieve successor metadata");
                    }
                    // Missing infrastructure triggers the real execute retry transition;
                    // A permanent final rejection bounds the fixture without faking a callback
                    // result; a transient 500 would require serving submission reconciliation.
                    let (status, body) = if !later_ordinal && ordinal == 1 { (200, r#"{"EvalID":"first"}"#) } else { (400, "{}") };
                    write!(stream, "HTTP/1.1 {status} OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
                    if !later_ordinal && ordinal == 1 {
                        let (mut status, _) = listener.accept().unwrap();
                        status.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                        let mut headers = Vec::new();
                        while !headers.ends_with(b"\r\n\r\n") {
                            let mut byte = [0];
                            status.read_exact(&mut byte).unwrap();
                            headers.push(byte[0]);
                        }
                        assert!(String::from_utf8(headers).unwrap().starts_with(&format!("GET /v1/job/{job}?")));
                        status.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}").unwrap();
                    }
                }
            });
            let result = NomadClient::new(backend.clone()).unwrap().execute(
                database.url(),
                &execution,
                key.as_bytes(),
                &mut |_| Ok(()),
                &registry,
                4096,
                &mut || Ok(false),
            );
            let error = result.unwrap_err();
            let error_message = error
                .get_ref()
                .map(|e| e.to_string())
                .unwrap_or_else(|| error.to_string());
            assert!(
                error_message.contains("Nomad job submission failed"),
                "Expected error message to contain 'Nomad job submission failed', got: {error_message}"
            );
            server.join().unwrap();
        });
        let follower = match registry.acquire(&key) {
            crate::shared_build::SharedBuildAccess::Follower(follower) => follower,
            _ => panic!("must follow"),
        };
        drop(execution);
        drop(leader);
        assert!(
            weak.upgrade().is_none(),
            "completion releases metadata despite follower"
        );
        drop(follower);
    }

    #[test]
    fn active_leader_manifest_reuses_only_exact_execution_inputs_and_drops_metadata() {
        use crate::backend::retained_input_tests::{metadata, request};
        struct CountingClosure(usize);
        impl crate::store::closure::StoreClosureBackend for CountingClosure {
            fn input_closure(
                &mut self,
                _: &[Vec<u8>],
            ) -> std::io::Result<Vec<crate::store::closure::ClosurePath>> {
                self.0 += 1;
                Ok(metadata())
            }
        }
        let request = request();
        let mut execution =
            crate::backend::BuildExecution::new("request", &request, Duration::from_secs(1))
                .unwrap();
        execution.set_input_closure(metadata()).unwrap();
        execution.set_target_name("nomad").unwrap();
        let registry = crate::shared_build::SharedBuildRegistry::new();
        let leader = match registry.acquire(&request.shared_build_key()) {
            crate::shared_build::SharedBuildAccess::Leader(leader) => leader,
            _ => panic!("must lead"),
        };
        registry
            .retain_input_closure(&execution, "exact-job", 7)
            .unwrap();
        let mut closure = CountingClosure(0);
        let retained = registry
            .input_closure(&request, "nomad", "exact-job", 7)
            .unwrap();
        let manifest = super::input_manifest(&request, &mut closure, Some(&retained)).unwrap();
        assert_eq!(closure.0, 0);
        assert_eq!(manifest.paths[0].nar_size, 42);
        assert_eq!(manifest.paths[0].nar_hash, metadata()[0].nar_hash);
        for (backend, job) in [("foreign", "exact-job"), ("nomad", "other-job")] {
            assert!(registry.input_closure(&request, backend, job, 7).is_none());
        }
        assert!(
            registry
                .input_closure(&request, "nomad", "exact-job", 8)
                .is_none()
        );
        let mut different_inputs = request.clone();
        different_inputs.set_input_closure(vec![]);
        assert!(
            registry
                .input_closure(&different_inputs, "nomad", "exact-job", 7)
                .is_none()
        );
        // Even a key collision/mismatched specification cannot authorize metadata.
        let mut different_spec = serde_json::to_value(&request).unwrap();
        different_spec["builder"] =
            serde_json::json!([47, 98, 105, 110, 47, 102, 97, 108, 115, 101]);
        let different_spec = serde_json::from_value(different_spec).unwrap();
        assert!(
            registry
                .input_closure(&different_spec, "nomad", "exact-job", 7)
                .is_none()
        );
        // A fresh registry after restart has no authority, even for the same job.
        assert!(
            crate::shared_build::SharedBuildRegistry::new()
                .input_closure(&request, "nomad", "exact-job", 7)
                .is_none()
        );
        let follower = match registry.acquire(&request.shared_build_key()) {
            crate::shared_build::SharedBuildAccess::Follower(follower) => follower,
            _ => panic!("must follow"),
        };
        let weak = Arc::downgrade(&retained);
        drop(retained);
        drop(execution);
        drop(leader);
        assert!(
            registry
                .input_closure(&request, "nomad", "exact-job", 7)
                .is_none()
        );
        assert!(
            weak.upgrade().is_none(),
            "leader lifetime owns metadata, not followers"
        );
        drop(follower);
        let manifest = super::input_manifest(&request, &mut closure, None).unwrap();
        assert_eq!(closure.0, 1, "recovery reconstructs from gateway");
        assert_eq!(manifest.paths[0].nar_size, 42);
        assert!(super::input_manifest(&request, &mut closure, Some(&[])).is_err());
        let mut incomplete = metadata();
        incomplete[0].nar_size = 0;
        assert!(super::input_manifest(&request, &mut closure, Some(&incomplete)).is_err());
        assert_eq!(
            closure.0, 1,
            "invalid retained metadata must not silently reconstruct"
        );
    }

    #[test]
    fn inputless_fetch_callback_manifest_starts_transfer() {
        let contents = br#"Derive([("out","/nix/store/11111111111111111111111111111111-fetch","sha256","0000000000000000000000000000000000000000000000000000000000000000")],[],[],"builtin","builtin:fetchurl",[],[("builder","builtin:fetchurl"),("name","fetch"),("out","/nix/store/11111111111111111111111111111111-fetch"),("system","builtin")])"#;
        let target = crate::backend::BackendTarget::new(
            "nomad",
            crate::backend::BackendKind::Nomad,
            "aarch64-linux",
            [] as [&str; 0],
        )
        .unwrap();
        let request = crate::build::BuildRequest::from_stored_derivation(
            b"/nix/store/22222222222222222222222222222222-fetch.drv",
            contents,
            &[target],
        )
        .unwrap();
        let mut closure = crate::store::closure::GatewayStoreClosureBackend::new(
            crate::store::daemon::GatewayStoreEndpoint::parse(
                "unix:///nonexistent-telchar-fixture/socket",
            )
            .unwrap(),
        );
        let manifest = super::input_manifest(&request, &mut closure, None).unwrap();
        assert!(manifest.paths.is_empty());
        assert_eq!(manifest.build.system, "builtin");
        crate::nomad::protocol::TransferSession::new(
            manifest, 8, 4096, 4096, 4096, 4096, 4096, 4096,
        )
        .unwrap();
    }

    #[test]
    fn failed_output_collection_logs_correlated_diagnostic_at_warn() {
        let captured = EventCapture::default();
        let dispatch =
            tracing::Dispatch::new(tracing_subscriber::registry().with(captured.clone()));
        tracing::dispatcher::with_default(&dispatch, || {
            super::log_output_collection_outcome(
                "backend-a",
                "job-a",
                "allocation-a",
                1,
                &super::BuildCollectionOutcome::Failed {
                    diagnostic: Some("builder exited with status 1".to_owned()),
                    nix_failure: None,
                },
            );
        });

        let events = captured.0.lock().expect("events lock");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, tracing::Level::WARN);
        assert!(
            events[0]
                .1
                .contains("event=\"nomad.callback.output_collection.completed\"")
        );
        assert!(events[0].1.contains("backend=\"backend-a\""));
        assert!(events[0].1.contains("job_id=\"job-a\""));
        assert!(events[0].1.contains("allocation_id=\"allocation-a\""));
        assert!(events[0].1.contains("result=\"failed\""));
        assert!(
            events[0]
                .1
                .contains("diagnostic=\"builder exited with status 1\"")
        );
    }

    #[test]
    fn validated_callback_log_reaches_attached_shared_build_session() {
        let shared_builds = crate::shared_build::SharedBuildRegistry::new();
        let leader = match shared_builds.acquire("callback-build") {
            crate::shared_build::SharedBuildAccess::Leader(leader) => leader,
            crate::shared_build::SharedBuildAccess::Follower(_) => panic!("build leads"),
        };
        let mut logs = leader.subscribe_logs(64);

        assert_eq!(
            publish_live_log(&shared_builds, "callback-build", b"callback-log"),
            1
        );
        assert_eq!(logs.drain(), vec![b"callback-log".to_vec()]);
    }

    #[test]
    fn phase_deadline_rejects_work_after_phase_timeout() {
        let deadline = phase_deadline(Instant::now(), Duration::ZERO, "invalid phase timeout")
            .unwrap_or_else(|error| panic!("deadline computes: {error}"));

        let error = ensure_before(deadline, "phase timed out").unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert_eq!(error.to_string(), "phase timed out");
    }

    #[test]
    fn output_collection_timeout_starts_when_output_transfer_begins() {
        let connection_deadline = Instant::now() + Duration::from_secs(60);
        let mut deadline = OutputCollectionDeadline::new(connection_deadline, Duration::ZERO);

        deadline
            .ensure_active()
            .expect("build may run before output transfer");
        deadline.start().expect("output collection deadline starts");
        let error = deadline.ensure_active().unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert_eq!(error.to_string(), "Nomad output collection timed out");
    }

    fn input_entries(count: usize) -> Vec<PathManifestEntry> {
        (0..count)
            .map(|index| PathManifestEntry {
                signatures: Vec::new(),
                path: format!("/nix/store/{index:032x}-input"),
                nar_hash: "sha256:00".to_owned(),
                nar_size: index as u64 + 1,
                references: Vec::new(),
                deriver: None,
                content_address: None,
            })
            .collect()
    }

    #[test]
    fn input_selection_preserves_request_order_and_rejects_unadmitted_paths() {
        let manifest = input_entries(8);
        let mut requested = PathSet {
            paths: [7, 0, 3].map(|index| manifest[index].path.clone()).to_vec(),
        };
        let selected = select_requested_inputs(&manifest, &requested).unwrap();
        assert_eq!(
            selected
                .entries
                .iter()
                .map(|entry| &entry.path)
                .collect::<Vec<_>>(),
            requested.paths.iter().collect::<Vec<_>>()
        );
        assert_eq!(
            selected.summary,
            InputTransferSummary {
                path_count: 3,
                nar_bytes: 13
            }
        );
        requested
            .paths
            .push("/nix/store/99999999999999999999999999999999-unadmitted".to_owned());
        assert_eq!(
            select_requested_inputs(&manifest, &requested)
                .unwrap_err()
                .to_string(),
            "Nomad input request is not admitted"
        );
    }

    #[test]
    fn input_selection_work_is_bounded() {
        let manifest = input_entries(256);
        let requested = PathSet {
            paths: manifest
                .iter()
                .rev()
                .map(|entry| entry.path.clone())
                .collect(),
        };
        let selected = select_requested_inputs(&manifest, &requested).unwrap();
        assert_eq!(selected.summary.path_count, manifest.len());
        assert!(
            selected.manifest_visits <= 3 * manifest.len(),
            "manifest_visits={}",
            selected.manifest_visits
        );
    }

    #[test]
    #[ignore = "manual input manifest selection benchmark"]
    fn input_selection_scale() {
        for count in [4_096, 8_192, 16_384] {
            let manifest = input_entries(count);
            let requested = PathSet {
                paths: manifest
                    .iter()
                    .rev()
                    .map(|entry| entry.path.clone())
                    .collect(),
            };
            let started = Instant::now();
            let selected =
                select_requested_inputs(std::hint::black_box(&manifest), &requested).unwrap();
            eprintln!(
                "input_selection entries={count} elapsed_us={} manifest_visits={}",
                started.elapsed().as_micros(),
                selected.manifest_visits
            );
            assert_eq!(selected.summary.path_count, count);
            assert_eq!(selected.summary.nar_bytes, (count * (count + 1) / 2) as u64);
            std::hint::black_box(selected);
        }
    }

    #[test]
    fn input_transfer_summary_counts_only_requested_paths() {
        let manifest_paths = vec![
            PathManifestEntry {
                signatures: Vec::new(),
                path: "/nix/store/00000000000000000000000000000000-present".to_owned(),
                nar_hash: "sha256:00".to_owned(),
                nar_size: 100,
                references: Vec::new(),
                deriver: None,
                content_address: None,
            },
            PathManifestEntry {
                signatures: Vec::new(),
                path: "/nix/store/11111111111111111111111111111111-missing".to_owned(),
                nar_hash: "sha256:11".to_owned(),
                nar_size: 250,
                references: Vec::new(),
                deriver: None,
                content_address: None,
            },
        ];
        let requested = PathSet {
            paths: vec![manifest_paths[1].path.clone()],
        };

        assert_eq!(
            select_requested_inputs(&manifest_paths, &requested)
                .expect("summary computes")
                .summary,
            InputTransferSummary {
                path_count: 1,
                nar_bytes: 250,
            }
        );
    }

    #[test]
    fn input_transfer_summary_rejects_size_overflow() {
        let manifest_paths = vec![
            PathManifestEntry {
                signatures: Vec::new(),
                path: "/nix/store/00000000000000000000000000000000-first".to_owned(),
                nar_hash: "sha256:00".to_owned(),
                nar_size: u64::MAX,
                references: Vec::new(),
                deriver: None,
                content_address: None,
            },
            PathManifestEntry {
                signatures: Vec::new(),
                path: "/nix/store/11111111111111111111111111111111-second".to_owned(),
                nar_hash: "sha256:11".to_owned(),
                nar_size: 1,
                references: Vec::new(),
                deriver: None,
                content_address: None,
            },
        ];
        let requested = PathSet {
            paths: manifest_paths
                .iter()
                .map(|entry| entry.path.clone())
                .collect(),
        };

        let error = select_requested_inputs(&manifest_paths, &requested)
            .expect_err("overflow must fail closed");

        assert_eq!(error.kind(), std::io::ErrorKind::Other);
        assert_eq!(error.to_string(), "Nomad input transfer size overflows");
    }

    #[test]
    fn taking_full_chunk_preserves_stream_buffer_capacity() {
        let mut chunk = Vec::with_capacity(262_144);
        chunk.resize(262_144, 1);

        let taken = take_chunk(&mut chunk);

        assert_eq!(taken.len(), 262_144);
        assert!(chunk.is_empty());
        assert_eq!(chunk.capacity(), 262_144);
    }
}
