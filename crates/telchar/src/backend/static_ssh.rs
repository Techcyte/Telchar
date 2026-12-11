//! Executes and recovers builds through operator-configured SSH builders with bounded streaming and exact output import.

use std::io::{self, Read, Seek, Write};
use std::process::{ChildStdin, ChildStdout, Stdio};
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

use nix_worker_protocol::{
    AddToStoreNarInfo, BuildDerivationClientRequest, BuildDerivationOutputRequest,
    WorkerBuildStatus, WorkerClient, WorkerPathInfo,
};

use crate::backend::{BuildBackend, BuildExecution, BuildResult, BuildStatus, OutputTrust};
use crate::service::config::StaticSshBackendConfig;
use crate::store::closure::GatewayStoreClosureBackend;
use crate::store::daemon::{GatewayStoreConnection, GatewayStoreEndpoint};

#[path = "static_ssh/health.rs"]
mod health;
mod pool;

pub(crate) use pool::ConnectionPool;

pub use health::{StaticSshHealth, StaticSshHealthCounts, StaticSshHealthState};

const MAXIMUM_BUILD_LOG_CHUNK_BYTES: usize = 8192;
const MAXIMUM_QUEUED_BUILD_LOG_CHUNKS: usize = 8;

pub fn recover_outputs(
    config: &StaticSshBackendConfig,
    gateway: &GatewayStoreEndpoint,
    outputs: &[String],
    timeout: Duration,
    object_admission: crate::service::transfer_limits::ObjectAdmissionState,
) -> io::Result<()> {
    let mut command = ssh_command(config);
    let mut child = ChildGuard::new(command.spawn()?);
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("static SSH stdin is unavailable"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("static SSH stdout is unavailable"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("static SSH stderr is unavailable"))?;
    let stderr_reader = std::thread::spawn(move || {
        let mut reader = stderr.take(MAXIMUM_BUILD_LOG_CHUNK_BYTES as u64);
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).map(|_| ())
    });
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    let gateway = gateway.clone();
    let outputs = outputs.to_vec();
    let worker = std::thread::spawn(move || {
        let result = recover_remote_outputs(
            WorkerStream { stdin, stdout },
            &gateway,
            &outputs,
            &object_admission,
        );
        let _ = sender.send(result);
    });
    let result = match receiver.recv_timeout(timeout) {
        Ok(result) => result,
        Err(RecvTimeoutError::Timeout) => {
            child.kill_and_reap();
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "static SSH output recovery timed out",
            ))
        }
        Err(RecvTimeoutError::Disconnected) => {
            Err(io::Error::other("static SSH output recovery failed"))
        }
    };
    child.kill_and_reap();
    worker
        .join()
        .map_err(|_| io::Error::other("static SSH output recovery failed"))?;
    stderr_reader
        .join()
        .map_err(|_| io::Error::other("static SSH output recovery failed"))??;
    result
}

fn recover_remote_outputs(
    stream: WorkerStream,
    gateway: &GatewayStoreEndpoint,
    outputs: &[String],
    object_admission: &crate::service::transfer_limits::ObjectAdmissionState,
) -> io::Result<()> {
    let _permit = object_admission.admit_inbound()?;
    let mut remote = WorkerClient::connect(stream)?;
    let mut remote_outputs = Vec::with_capacity(outputs.len());
    for output in outputs {
        let path = output.as_bytes().to_vec();
        let info = remote.query_path_info(&path)?.ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "remote output is unavailable")
        })?;
        remote_outputs.push((path, info));
    }
    validate_transfer_sizes(
        &crate::service::transfer_limits::TransferLimits::from_environment()?,
        remote_outputs.iter().map(|(_, info)| info.nar_size()),
        true,
    )?;
    for (path, info) in order_remote_outputs_by_references(remote_outputs)? {
        copy_remote_path_to_gateway(&mut remote, gateway, &path, &info, object_admission.rates())?;
        let mut verification = GatewayStoreConnection::connect(gateway)?;
        if verification.query_path_info(&path)?.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "build output verification failed",
            ));
        }
    }
    Ok(())
}

pub(super) fn verify_backend(config: &StaticSshBackendConfig, timeout: Duration) -> io::Result<()> {
    let mut command = ssh_command(config);
    let mut child = ChildGuard::new(command.spawn()?);
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("static SSH stdin is unavailable"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("static SSH stdout is unavailable"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("static SSH stderr is unavailable"))?;
    let stderr_reader = std::thread::spawn(move || {
        let mut reader = stderr.take(MAXIMUM_BUILD_LOG_CHUNK_BYTES as u64);
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).map(|_| ())
    });
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    let worker = std::thread::spawn(move || {
        let result = WorkerClient::connect(WorkerStream { stdin, stdout }).map(|_| ());
        let _ = sender.send(result);
    });
    let result = match receiver.recv_timeout(timeout) {
        Ok(result) => result,
        Err(RecvTimeoutError::Timeout) => {
            child.kill_and_reap();
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "static SSH verification timed out",
            ))
        }
        Err(RecvTimeoutError::Disconnected) => {
            Err(io::Error::other("static SSH verification failed"))
        }
    };
    child.kill_and_reap();
    worker
        .join()
        .map_err(|_| io::Error::other("static SSH verification failed"))?;
    stderr_reader
        .join()
        .map_err(|_| io::Error::other("static SSH verification failed"))??;
    result.map_err(|_| io::Error::other("static SSH worker protocol failed"))
}

pub struct StaticSshBackend {
    database: Option<crate::persistence::Database>,
    shared_builds: Option<std::sync::Arc<crate::shared_build::SharedBuildRegistry>>,
    connections: ConnectionPool,
    config: StaticSshBackendConfig,
    gateway: GatewayStoreEndpoint,
    object_admission: crate::service::transfer_limits::ObjectAdmissionState,
}

impl StaticSshBackend {
    pub fn new(
        config: StaticSshBackendConfig,
        gateway: GatewayStoreEndpoint,
        object_admission: crate::service::transfer_limits::ObjectAdmissionState,
    ) -> Self {
        let connections = ConnectionPool::new(config.maximum_connections());
        Self::with_connections(config, gateway, object_admission, connections)
    }

    pub(crate) fn with_connections(
        config: StaticSshBackendConfig,
        gateway: GatewayStoreEndpoint,
        object_admission: crate::service::transfer_limits::ObjectAdmissionState,
        connections: ConnectionPool,
    ) -> Self {
        Self {
            database: None,
            shared_builds: None,
            config,
            gateway,
            object_admission,
            connections,
        }
    }

    pub(crate) fn with_database(
        mut self,
        database: crate::persistence::Database,
        shared_builds: std::sync::Arc<crate::shared_build::SharedBuildRegistry>,
    ) -> Self {
        self.database = Some(database);
        self.shared_builds = Some(shared_builds);
        self
    }

    fn execute_request(
        &mut self,
        execution: &BuildExecution<'_>,
        logs: &mut dyn FnMut(&[u8]) -> io::Result<()>,
        cancelled: &mut dyn FnMut() -> io::Result<bool>,
    ) -> io::Result<BuildResult> {
        let started = Instant::now();
        let derivation_path = String::from_utf8_lossy(execution.build().derivation_path());
        tracing::info!(
            event = "static_ssh.build.dispatched",
            derivation_path = %derivation_path,
            backend = self.config.target().name(),
            destination = self.config.destination(),
            system = execution.build().system(),
            required_features = ?execution.build().required_system_features(),
            "static SSH build dispatched"
        );
        let result = self.execute_transport(execution, logs, cancelled);
        let result_name = if result.is_ok() {
            "succeeded"
        } else {
            "failed"
        };
        match &result {
            Ok(_) => tracing::info!(
                event = "static_ssh.build.completed",
                derivation_path = %derivation_path,
                backend = self.config.target().name(),
                destination = self.config.destination(),
                result = result_name,
                duration_ms = started.elapsed().as_millis(),
                "static SSH build completed"
            ),
            Err(error) => tracing::warn!(
                event = "static_ssh.build.completed",
                derivation_path = %derivation_path,
                backend = self.config.target().name(),
                destination = self.config.destination(),
                result = result_name,
                reason = error.to_string(),
                duration_ms = started.elapsed().as_millis(),
                "static SSH build completed"
            ),
        }
        result
    }

    fn execute_transport(
        &mut self,
        execution: &BuildExecution<'_>,
        logs: &mut dyn FnMut(&[u8]) -> io::Result<()>,
        cancelled: &mut dyn FnMut() -> io::Result<bool>,
    ) -> io::Result<BuildResult> {
        let started = Instant::now();
        tracing::trace!(
            event = "backend.static_ssh.transport.started",
            operation = "execute",
            backend_name = self.config.target().name(),
            "static SSH transport operation started"
        );
        let deadline = Instant::now() + execution.timeout();
        let mut lease = self.connections.acquire(deadline, cancelled)?;
        let active = std::sync::Mutex::new(pool::ActiveConnection::default());
        let (log_sender, log_receiver) =
            std::sync::mpsc::sync_channel(MAXIMUM_QUEUED_BUILD_LOG_CHUNKS);
        let (result_sender, result_receiver) = std::sync::mpsc::sync_channel(1);
        let gateway = self.gateway.clone();
        let object_admission = self.object_admission.clone();
        let collecting = self
            .database
            .as_ref()
            .map(|database| {
                let path = std::str::from_utf8(execution.build().derivation_path())
                    .map_err(io::Error::other)?;
                let attempt = crate::persistence::read_shared_build_attempt(database, path)
                    .map_err(io::Error::other)?
                    .ok_or_else(|| io::Error::other("SSH build attempt is unavailable"))?;
                Ok::<_, io::Error>((database, path, attempt.attempt_id))
            })
            .transpose()?;

        let result = std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let result = (|| {
                    pool::Connection::prepare(&mut lease, &self.config, &active)?;
                    execute_remote_build(
                        &mut lease,
                        &self.config,
                        &active,
                        &gateway,
                        execution,
                        &log_sender,
                        &object_admission,
                        &mut |paths| {
                            if let Some((database, path, attempt)) = collecting {
                                self.shared_builds
                                    .as_ref()
                                    .ok_or_else(|| {
                                        io::Error::other("missing shared build registry")
                                    })?
                                    .record_worker_outputs(
                                        &execution.build().shared_build_key(),
                                        attempt,
                                        paths,
                                    )?;
                                crate::persistence::collect_shared_build_execution(
                                    database, path, attempt,
                                )
                                .map_err(io::Error::other)?;
                            }
                            Ok(())
                        },
                    )
                })();
                let _ = result_sender.send(result);
            });
            let result = (|| {
                loop {
                    let logs_pending = forward_logs(&log_receiver, logs)?;
                    active
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .forward_diagnostic(logs)?;
                    if let Ok(result) = result_receiver.try_recv() {
                        forward_logs(&log_receiver, logs)?;
                        return result;
                    }
                    if cancelled()? {
                        return Err(io::Error::new(
                            io::ErrorKind::ConnectionAborted,
                            "build requester disconnected",
                        ));
                    }
                    if Instant::now() >= deadline {
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "build timed out"));
                    }
                    if !logs_pending {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
            })();
            if result.is_err() {
                active.lock().unwrap_or_else(|p| p.into_inner()).stop();
            }
            drop(log_receiver);
            worker
                .join()
                .map_err(|_| io::Error::other("static SSH worker failed"))?;
            result
        });
        active
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .forward_diagnostic(logs)?;
        let result = result?;
        lease.recycle();
        tracing::trace!(
            event = "backend.static_ssh.transport.completed",
            operation = "execute",
            backend_name = self.config.target().name(),
            result = "succeeded",
            duration_ms = started.elapsed().as_millis(),
            "static SSH transport operation completed"
        );
        Ok(result)
    }
}

impl BuildBackend for StaticSshBackend {
    fn execute_with_logs(
        &mut self,
        execution: &BuildExecution<'_>,
        logs: &mut dyn FnMut(&[u8]) -> io::Result<()>,
        cancelled: &mut dyn FnMut() -> io::Result<bool>,
    ) -> io::Result<BuildResult> {
        self.execute_request(execution, logs, cancelled)
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_remote_build(
    lease: &mut pool::Lease,
    config: &StaticSshBackendConfig,
    active: &std::sync::Mutex<pool::ActiveConnection>,
    gateway: &GatewayStoreEndpoint,
    execution: &BuildExecution<'_>,
    logs: &std::sync::mpsc::SyncSender<Vec<u8>>,
    object_admission: &crate::service::transfer_limits::ObjectAdmissionState,
    collecting: &mut dyn FnMut(Vec<crate::store::closure::ClosurePath>) -> io::Result<()>,
) -> io::Result<BuildResult> {
    let build = execution.build();
    let roots = build.input_sources().to_vec();
    let mut closure = GatewayStoreClosureBackend::new(gateway.clone());
    let closure_started = Instant::now();
    tracing::trace!(
        event = "backend.static_ssh.closure.started",
        root_count = roots.len(),
        "static SSH closure query started"
    );
    let closure = execution.resolve_input_closure(&mut closure)?;
    tracing::trace!(
        event = "backend.static_ssh.closure.completed",
        path_count = closure.len(),
        duration_ms = closure_started.elapsed().as_millis(),
        "static SSH closure query completed"
    );
    let closure_paths = closure
        .iter()
        .map(|path| path.store_path.as_bytes().to_vec())
        .collect::<Vec<_>>();
    let missing_started = Instant::now();
    {
        let remote = lease
            .connection
            .as_mut()
            .expect("prepared connection")
            .remote
            .as_mut()
            .expect("connected worker");
        remote
            .set_options(&crate::service::config::OutputSubstitution::Passthru.worker_options())?;
        for path in &closure_paths {
            remote.add_temporary_root(path)?;
        }
    }
    let inputs = select_remote_inputs(lease, config, active, &closure)?;
    let remote = lease
        .connection
        .as_mut()
        .expect("prepared connection")
        .remote
        .as_mut()
        .expect("connected worker");
    if inputs.iter().any(|path| {
        execution
            .store_local_inputs()
            .contains(path.store_path.as_bytes())
    }) {
        return Err(io::Error::other(
            "speculative input is unavailable on the producing store",
        ));
    }
    for path in &closure_paths {
        remote.add_temporary_root(path)?;
    }
    tracing::debug!(
        event = "backend.static_ssh.inputs.selected",
        closure_path_count = closure_paths.len(),
        missing_path_count = inputs.len(),
        duration_ms = missing_started.elapsed().as_millis(),
        "static SSH missing inputs selected"
    );
    validate_transfer_sizes(
        &crate::service::transfer_limits::TransferLimits::from_environment()?,
        inputs.iter().map(|path| path.nar_size),
        false,
    )?;
    let input_count = inputs.len();
    let mut source = GatewayStoreConnection::connect(gateway)?;
    if !inputs.is_empty() {
        let references = inputs
            .iter()
            .map(|path| {
                path.references
                    .iter()
                    .map(|value| value.as_bytes().to_vec())
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        let signatures = inputs
            .iter()
            .map(|path| {
                crate::store::closure::query_input_signatures(
                    &mut source,
                    &path.store_path,
                    &path.nar_hash,
                    path.nar_size,
                    &path.references,
                )?
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::NotFound, "gateway input is unavailable")
                })
            })
            .collect::<io::Result<Vec<_>>>()?;
        let metadata = inputs
            .iter()
            .zip(&references)
            .zip(&signatures)
            .map(|((path, references), signatures)| AddToStoreNarInfo {
                path: path.store_path.as_bytes(),
                deriver: path.deriver.as_deref().map(str::as_bytes),
                nar_hash_hex: &path.nar_hash,
                references,
                registration_time: 0,
                nar_size: path.nar_size,
                ultimate: false,
                signatures,
                content_address: path.content_address.as_deref().map(str::as_bytes),
            })
            .collect::<Vec<_>>();
        remote.add_multiple_to_store(
            &metadata,
            |index, sink| {
                let path = &inputs[index];
                let _permit = object_admission.admit_outbound()?;
                let started = Instant::now();
                crate::service::metrics::transfer_started("outbound", "build_input", "static_ssh");
                let result = (|| {
                    let _reservation = reserve_staging(path.nar_size)?;
                    let mut nar = create_staging_file()?;
                    let mut limited = crate::service::transfer_limits::RateWriter::new(
                        &mut nar,
                        object_admission.rates(),
                        false,
                    );
                    source.nar_from_path(
                        path.store_path.as_bytes(),
                        path.nar_size,
                        &mut limited,
                    )?;
                    nar.rewind()?;
                    let mut observed = telchar_telemetry::TransferIo::new(
                        &mut nar,
                        telchar_telemetry::TransferSide::Source,
                    );
                    std::io::copy(&mut observed, sink)?;
                    Ok(())
                })();
                match &result {
                    Ok(()) => crate::service::metrics::transfer_finished(
                        "outbound",
                        "build_input",
                        "static_ssh",
                        path.nar_size,
                        started.elapsed(),
                    ),
                    Err(error) => crate::service::metrics::transfer_failed(
                        "outbound",
                        "build_input",
                        "static_ssh",
                        crate::service::metrics::io_failure_class(error),
                        started.elapsed(),
                    ),
                }
                result
            },
            false,
            true,
        )?;
        for path in &inputs {
            crate::service::metrics::input_supplied(
                "static_ssh",
                config.target().name(),
                "gateway",
                path.nar_size,
            );
        }
    }

    tracing::debug!(
        event = "backend.static_ssh.inputs.staged",
        path_count = input_count,
        "static SSH inputs staged"
    );
    let outputs = build
        .output_authorities()
        .iter()
        .map(|output| BuildDerivationOutputRequest {
            name: output.name(),
            path: output.path(),
            hash_algorithm: output.hash_algorithm(),
            hash: output.hash(),
        })
        .collect::<Vec<_>>();
    let request = BuildDerivationClientRequest {
        drv_path: build.derivation_path(),
        outputs: &outputs,
        input_sources: build.input_sources(),
        platform: build.system().as_bytes(),
        builder: build.builder(),
        arguments: build.arguments(),
        environment: build.environment(),
    };
    let build_started = Instant::now();
    tracing::trace!(
        event = "backend.static_ssh.protocol.started",
        operation = "build_derivation",
        output_count = outputs.len(),
        "static SSH worker protocol operation started"
    );
    // Preparation roots stay live on this pool-accounted connection. Build options
    // apply only after the input phase has finished; the next lease resets them.
    for path in &closure_paths {
        remote.add_temporary_root(path)?;
    }
    let valid = remote.query_valid_paths(&closure_paths, false)?;
    let valid = valid
        .iter()
        .map(Vec::as_slice)
        .collect::<std::collections::BTreeSet<_>>();
    if closure_paths
        .iter()
        .any(|path| !valid.contains(path.as_slice()))
    {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "prepared SSH input is unavailable",
        ));
    }
    remote
        .set_options(&execution.output_substitution().worker_options())
        .map_err(|_| io::Error::other("static SSH execution options failed"))?;
    let remote_result =
        remote.build_derivation(&request, &mut |message| send_logs(logs, message))?;
    tracing::trace!(
        event = "backend.static_ssh.protocol.completed",
        operation = "build_derivation",
        result = "succeeded",
        duration_ms = build_started.elapsed().as_millis(),
        "static SSH worker protocol operation completed"
    );
    if let WorkerBuildStatus::Failed(status) = remote_result.status() {
        return BuildResult::failed(crate::backend::BuildFailure {
            status,
            message: remote_result.message().to_owned(),
        });
    }
    let mut actual_outputs = remote_result.outputs().to_vec();
    actual_outputs.sort();
    let mut expected_outputs = build.expected_outputs().to_vec();
    expected_outputs.sort();
    if actual_outputs != expected_outputs {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "build output set mismatch",
        ));
    }

    let worker_closure = remote_output_closure(
        remote,
        &expected_outputs
            .iter()
            .map(|(_, path)| path.clone())
            .collect::<Vec<_>>(),
    )?;
    collecting(worker_closure)?;
    let _permit = object_admission.admit_inbound()?;
    let mut remote_outputs = Vec::with_capacity(expected_outputs.len());
    for (_, path) in &expected_outputs {
        let info = remote.query_path_info(path)?.ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "remote output is unavailable")
        })?;
        remote_outputs.push((path.clone(), info));
    }
    validate_transfer_sizes(
        &crate::service::transfer_limits::TransferLimits::from_environment()?,
        remote_outputs.iter().map(|(_, info)| info.nar_size()),
        true,
    )?;
    for (path, info) in order_remote_outputs_by_references(remote_outputs)? {
        copy_remote_path_to_gateway(remote, gateway, &path, &info, object_admission.rates())?;
        let mut verification = GatewayStoreConnection::connect(gateway)?;
        if verification.query_path_info(&path)?.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "build output verification failed",
            ));
        }
    }

    BuildResult::new(
        match remote_result.status() {
            WorkerBuildStatus::Built => BuildStatus::Built,
            WorkerBuildStatus::AlreadyValid => BuildStatus::AlreadyValid,
            WorkerBuildStatus::Failed(_) => {
                unreachable!("failure returned before output validation")
            }
        },
        build.expected_outputs().to_vec(),
        OutputTrust::TrustedExecutor,
    )
}

fn select_remote_inputs(
    lease: &mut pool::Lease,
    config: &StaticSshBackendConfig,
    active: &std::sync::Mutex<pool::ActiveConnection>,
    closure: &[crate::store::closure::ClosurePath],
) -> io::Result<Vec<crate::store::closure::ClosurePath>> {
    let started = Instant::now();
    let closure_paths = closure
        .iter()
        .map(|path| path.store_path.as_bytes().to_vec())
        .collect::<Vec<_>>();
    let remote = lease
        .connection
        .as_mut()
        .expect("prepared connection")
        .remote
        .as_mut()
        .expect("connected worker");
    let missing = remote.query_missing(&closure_paths)?;
    let mut inputs = select_missing_inputs(closure, &missing)?;
    let missing_count = inputs.len();
    if config.input_source() == crate::service::config::InputSource::Substituters
        && !inputs.is_empty()
    {
        let paths = inputs
            .iter()
            .map(|path| path.store_path.as_bytes().to_vec())
            .collect::<Vec<_>>();
        let result = lease
            .connection
            .as_mut()
            .expect("prepared connection")
            .substitute(&paths, config.input_substitution_timeout());
        if result.is_err() {
            tracing::warn!(
                event = "static_ssh.input_substitution.fallback",
                backend = config.target().name(),
                "worker input substitution failed; falling back to gateway"
            );
            lease.connection = None;
            pool::Connection::prepare(lease, config, active)?;
        }
        let remote = lease
            .connection
            .as_mut()
            .expect("prepared connection")
            .remote
            .as_mut()
            .expect("connected worker");
        let valid = remote.query_valid_paths(&paths, false)?;
        crate::store::input_source::validate_valid_paths(&paths, &valid)?;
        let valid = valid
            .iter()
            .map(Vec::as_slice)
            .collect::<std::collections::BTreeSet<_>>();
        inputs.retain(|path| {
            if valid.contains(path.store_path.as_bytes()) {
                crate::service::metrics::input_supplied(
                    "static_ssh",
                    config.target().name(),
                    "substituters",
                    path.nar_size,
                );
                false
            } else {
                true
            }
        });
    }
    tracing::debug!(
        event = "backend.static_ssh.inputs.selected",
        path_count = closure.len(),
        missing_count,
        gateway_count = inputs.len(),
        duration_us = started.elapsed().as_micros(),
        "static SSH input selection completed"
    );
    Ok(inputs)
}

fn remote_output_closure(
    remote: &mut WorkerClient<WorkerStream>,
    roots: &[Vec<u8>],
) -> io::Result<Vec<crate::store::closure::ClosurePath>> {
    let mut pending = roots
        .iter()
        .cloned()
        .collect::<std::collections::BTreeSet<_>>();
    let mut paths = std::collections::BTreeMap::new();
    let mut bytes = 0_usize;
    while let Some(path) = pending.pop_first() {
        if paths.contains_key(&path) {
            continue;
        }
        bytes = bytes
            .checked_add(path.len())
            .filter(|bytes| *bytes <= 1024 * 1024)
            .ok_or_else(|| io::Error::other("remote output closure exceeds byte limit"))?;
        if paths.len() >= nix_worker_protocol::MAXIMUM_BUILD_DERIVATION_INPUT_SOURCES {
            return Err(io::Error::other("remote output closure exceeds path limit"));
        }
        let info = remote
            .query_path_info(&path)?
            .ok_or_else(|| io::Error::other("remote output closure path is unavailable"))?;
        pending.extend(
            info.references()
                .iter()
                .filter(|reference| !paths.contains_key(*reference))
                .cloned(),
        );
        paths.insert(
            path.clone(),
            crate::store::closure::ClosurePath {
                store_path: String::from_utf8(path).map_err(io::Error::other)?,
                nar_hash: info.nar_hash_hex().to_owned(),
                nar_size: info.nar_size(),
                references: info
                    .references()
                    .iter()
                    .map(|path| String::from_utf8(path.clone()).map_err(io::Error::other))
                    .collect::<io::Result<_>>()?,
                deriver: info
                    .deriver()
                    .map(|path| String::from_utf8(path.to_vec()).map_err(io::Error::other))
                    .transpose()?,
                content_address: info
                    .content_address()
                    .map(|value| String::from_utf8(value.to_vec()).map_err(io::Error::other))
                    .transpose()?,
            },
        );
    }
    let paths = paths.into_values().collect::<Vec<_>>();
    crate::store::closure::validate_input_closure(roots, &paths, false)?;
    Ok(paths)
}

fn select_missing_inputs(
    closure: &[crate::store::closure::ClosurePath],
    missing: &nix_worker_protocol::WorkerMissingPaths,
) -> io::Result<Vec<crate::store::closure::ClosurePath>> {
    let missing_paths = missing
        .will_build
        .iter()
        .chain(&missing.will_substitute)
        .chain(&missing.unknown)
        .map(Vec::as_slice)
        .collect::<std::collections::BTreeSet<_>>();
    if missing_paths.len()
        != missing.will_build.len() + missing.will_substitute.len() + missing.unknown.len()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "remote missing input set contains duplicates",
        ));
    }
    let selected = closure
        .iter()
        .filter(|path| missing_paths.contains(path.store_path.as_bytes()))
        .cloned()
        .collect::<Vec<_>>();
    if selected.len() != missing_paths.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "remote missing input set contains an unexpected path",
        ));
    }
    order_by_references(
        selected,
        |path| &path.store_path,
        |path| &path.references,
        "static SSH build inputs contain a reference cycle",
    )
}

fn validate_transfer_sizes(
    limits: &crate::service::transfer_limits::TransferLimits,
    sizes: impl IntoIterator<Item = u64>,
    inbound: bool,
) -> io::Result<()> {
    let (byte_limit, object_limit) = if inbound {
        (
            limits.maximum_inbound_session_bytes,
            limits.maximum_inbound_session_objects,
        )
    } else {
        (
            limits.maximum_outbound_session_bytes,
            limits.maximum_outbound_session_objects,
        )
    };
    let mut total = 0_u64;
    for (index, size) in sizes.into_iter().enumerate() {
        total = total.checked_add(size).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "static SSH transfer size overflow",
            )
        })?;
        if size > limits.maximum_object_bytes || total > byte_limit || index as u64 >= object_limit
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "static SSH transfer limit exceeded",
            ));
        }
    }
    Ok(())
}

type RemoteBuildOutput = (Vec<u8>, WorkerPathInfo);

fn order_remote_outputs_by_references(
    outputs: Vec<RemoteBuildOutput>,
) -> io::Result<Vec<RemoteBuildOutput>> {
    order_by_references(
        outputs,
        |(path, _)| path,
        |(_, info)| info.references(),
        "static SSH build outputs contain a reference cycle",
    )
}

fn order_by_references<T, P: Ord + Clone>(
    paths: Vec<T>,
    path: impl Fn(&T) -> &P,
    references: impl Fn(&T) -> &[P],
    cycle_error: &'static str,
) -> io::Result<Vec<T>> {
    let started = Instant::now();
    let mut dependents = paths
        .iter()
        .map(|entry| (path(entry).clone(), Vec::new()))
        .collect::<std::collections::BTreeMap<_, _>>();
    let mut unresolved = vec![0_usize; paths.len()];
    let mut reference_count = 0_usize;
    for (index, entry) in paths.iter().enumerate() {
        for reference in references(entry) {
            reference_count += 1;
            if reference != path(entry)
                && let Some(dependents) = dependents.get_mut(reference)
            {
                dependents.push(index);
                unresolved[index] += 1;
            }
        }
    }
    // Original-index priority selects the first eligible pending entry, including
    // when an earlier referrer becomes ready before an independent path.
    let mut ready = unresolved
        .iter()
        .enumerate()
        .filter_map(|(index, count)| (*count == 0).then_some(index))
        .collect::<std::collections::BTreeSet<_>>();
    let mut pending = paths.into_iter().map(Some).collect::<Vec<_>>();
    let mut ordered = Vec::with_capacity(pending.len());
    while let Some(index) = ready.pop_first() {
        let entry = pending[index].take().expect("ready entry is pending");
        // Only the first import of a path releases its reverse edges. Repeated
        // references each have a matching count and edge, so they balance too.
        if let Some(dependents) = dependents.remove(path(&entry)) {
            for dependent in dependents {
                unresolved[dependent] -= 1;
                if unresolved[dependent] == 0 {
                    ready.insert(dependent);
                }
            }
        }
        ordered.push(entry);
    }
    tracing::debug!(
        event = "backend.static_ssh.references.ordered",
        path_count = pending.len(),
        reference_count,
        ordered_count = ordered.len(),
        duration_us = started.elapsed().as_micros(),
        "static SSH reference ordering completed"
    );
    if ordered.len() != pending.len() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, cycle_error));
    }
    Ok(ordered)
}

fn copy_remote_path_to_gateway(
    remote: &mut WorkerClient<WorkerStream>,
    gateway: &GatewayStoreEndpoint,
    path: &[u8],
    metadata: &WorkerPathInfo,
    rates: crate::service::transfer_limits::RateAdmissionState,
) -> io::Result<()> {
    let started = Instant::now();
    crate::service::metrics::transfer_started("inbound", "build_output", "static_ssh");
    let result = (|| {
        let _reservation = reserve_staging(metadata.nar_size())?;
        let mut nar = create_staging_file()?;
        {
            let mut sink = telchar_telemetry::TransferIo::new(
                crate::service::transfer_limits::RateWriter::new(&mut nar, rates, true),
                telchar_telemetry::TransferSide::Destination,
            );
            remote.nar_from_path(path, metadata.nar_size(), &mut sink)?;
        }
        nar.rewind()?;
        let mut destination = GatewayStoreConnection::connect(gateway)?;
        destination
            .add_to_store_nar(&add_info(path, metadata), &mut nar, false, true)
            .map_err(|error| io::Error::new(error.kind(), "static SSH output import failed"))
    })();
    record_static_ssh_transfer(result, "inbound", "build_output", metadata, started)
}

fn record_static_ssh_transfer(
    result: io::Result<()>,
    direction: &str,
    purpose: &str,
    metadata: &WorkerPathInfo,
    started: Instant,
) -> io::Result<()> {
    match &result {
        Ok(()) => crate::service::metrics::transfer_finished(
            direction,
            purpose,
            "static_ssh",
            metadata.nar_size(),
            started.elapsed(),
        ),
        Err(error) => crate::service::metrics::transfer_failed(
            direction,
            purpose,
            "static_ssh",
            crate::service::metrics::io_failure_class(error),
            started.elapsed(),
        ),
    }
    result
}

fn reserve_staging(nar_size: u64) -> io::Result<crate::service::disk_reserve::DiskReservation> {
    let directory = std::env::var_os("TELCHAR_IMPORT_STAGING_DIRECTORY")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("telchar-import"));
    std::fs::create_dir_all(&directory)?;
    crate::service::disk_reserve::DiskReserve::from_environment()?
        .reserve_transfer(
            &crate::service::disk_reserve::OsDiskReserveProbe,
            &crate::service::disk_reserve::gateway_store_directory()?,
            &directory,
            nar_size,
        )
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::StorageFull,
                "static SSH transfer disk reserve rejected",
            )
        })
}

fn create_staging_file() -> io::Result<std::fs::File> {
    let directory = std::env::var_os("TELCHAR_IMPORT_STAGING_DIRECTORY")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("telchar-import"));
    std::fs::create_dir_all(&directory)?;
    for attempt in 0..100 {
        let path = directory.join(format!(
            "static-ssh-output-{}-{attempt}",
            std::process::id()
        ));
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => {
                std::fs::remove_file(path)?;
                return Ok(file);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "static SSH output staging file is unavailable",
    ))
}

fn add_info<'a>(path: &'a [u8], metadata: &'a WorkerPathInfo) -> AddToStoreNarInfo<'a> {
    AddToStoreNarInfo {
        path,
        deriver: metadata.deriver(),
        nar_hash_hex: metadata.nar_hash_hex(),
        references: metadata.references(),
        registration_time: metadata.registration_time(),
        nar_size: metadata.nar_size(),
        ultimate: false,
        signatures: metadata.signatures(),
        content_address: metadata.content_address(),
    }
}

fn send_logs(sender: &std::sync::mpsc::SyncSender<Vec<u8>>, message: &[u8]) -> io::Result<()> {
    for chunk in message.chunks(MAXIMUM_BUILD_LOG_CHUNK_BYTES) {
        sender
            .send(chunk.to_vec())
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "build log receiver closed"))?;
    }
    Ok(())
}

fn forward_logs(
    receiver: &std::sync::mpsc::Receiver<Vec<u8>>,
    logs: &mut dyn FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<bool> {
    for _ in 0..MAXIMUM_QUEUED_BUILD_LOG_CHUNKS {
        let Ok(chunk) = receiver.try_recv() else {
            return Ok(false);
        };
        logs(&chunk)?;
    }
    Ok(true)
}

struct WorkerStream {
    stdin: ChildStdin,
    stdout: ChildStdout,
}

impl Read for WorkerStream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.stdout.read(buffer)
    }
}

impl Write for WorkerStream {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.stdin.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stdin.flush()
    }
}

struct ChildGuard {
    child: Option<std::process::Child>,
}

impl ChildGuard {
    fn new(child: std::process::Child) -> Self {
        Self { child: Some(child) }
    }

    fn kill_and_reap(&mut self) {
        if let Some(mut child) = self.child.take() {
            let pid = rustix::process::Pid::from_raw(child.id() as rustix::process::RawPid);
            if let Some(pid) = pid {
                let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl std::ops::Deref for ChildGuard {
    type Target = std::process::Child;

    fn deref(&self) -> &Self::Target {
        self.child.as_ref().expect("static SSH process available")
    }
}

impl std::ops::DerefMut for ChildGuard {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.child.as_mut().expect("static SSH process available")
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.kill_and_reap();
    }
}

fn ssh_command(config: &StaticSshBackendConfig) -> std::process::Command {
    let mut command = std::process::Command::new(config.ssh_program());
    configure_child_lifecycle(&mut command);
    command
        .args([
            "-T",
            "-o",
            "BatchMode=yes",
            "-o",
            "ControlMaster=no",
            "-o",
            "ControlPath=none",
            "-o",
            "ClearAllForwardings=yes",
            "-o",
            "IdentitiesOnly=yes",
            "-o",
            "StrictHostKeyChecking=yes",
            "-o",
        ])
        .arg(format!(
            "UserKnownHostsFile={}",
            config.known_hosts_file().display()
        ))
        .arg("-i")
        .arg(config.identity_file())
        .arg("-p")
        .arg(config.port().to_string())
        .arg(config.destination())
        .arg("nix-daemon --stdio")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn configure_child_lifecycle(command: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;

    unsafe {
        command.pre_exec(|| {
            rustix::process::set_parent_process_death_signal(Some(rustix::process::Signal::KILL))
                .map_err(io::Error::from)?;
            rustix::process::setpgid(None, None).map_err(io::Error::from)?;
            Ok(())
        });
    }
}

#[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
fn configure_child_lifecycle(_command: &mut std::process::Command) {}

#[cfg(test)]
mod tests {
    use super::*;
    use nix_worker_protocol::WorkerMissingPaths;

    fn closure_path(store_path: &str) -> crate::store::closure::ClosurePath {
        crate::store::closure::ClosurePath {
            store_path: store_path.to_owned(),
            nar_hash: "sha256:00".to_owned(),
            nar_size: 1,
            references: Vec::new(),
            deriver: None,
            content_address: None,
        }
    }

    #[test]
    fn transfer_metadata_rejects_object_and_aggregate_overflow() {
        let limits = crate::service::transfer_limits::TransferLimits {
            maximum_object_bytes: 4,
            maximum_inbound_session_bytes: 6,
            maximum_outbound_session_bytes: 6,
            ..Default::default()
        };
        assert!(validate_transfer_sizes(&limits, [4, 2], true).is_ok());
        assert!(validate_transfer_sizes(&limits, [4, 3], true).is_err());
        assert!(validate_transfer_sizes(&limits, [5], false).is_err());
        assert!(validate_transfer_sizes(&limits, [u64::MAX, 1], false).is_err());
    }

    #[test]
    fn orders_remote_output_dependencies_before_referrers() {
        let output = b"/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-output".to_vec();
        let dependency = b"/nix/store/zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz-dependency".to_vec();
        let outputs = vec![
            (
                output.clone(),
                WorkerPathInfo::new(
                    None,
                    "0".repeat(64),
                    vec![output.clone(), dependency.clone()],
                    0,
                    1,
                    false,
                    vec![],
                    None,
                ),
            ),
            (
                dependency.clone(),
                WorkerPathInfo::new(
                    None,
                    "0".repeat(64),
                    vec![dependency.clone()],
                    0,
                    1,
                    false,
                    vec![],
                    None,
                ),
            ),
        ];

        let ordered = order_remote_outputs_by_references(outputs).expect("output order resolves");

        assert_eq!(ordered[0].0, dependency);
        assert_eq!(ordered[1].0, output);
    }

    #[test]
    fn stages_missing_dependencies_before_referrers() {
        let parent = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-parent";
        let dependency = "/nix/store/zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz-dependency";
        let present = "/nix/store/11111111111111111111111111111111-present";
        let mut parent_path = closure_path(parent);
        parent_path.references = vec![parent.into(), dependency.into(), present.into()];
        let remote = WorkerMissingPaths {
            will_build: Vec::new(),
            will_substitute: Vec::new(),
            unknown: vec![parent.as_bytes().to_vec(), dependency.as_bytes().to_vec()],
            download_size: 0,
            nar_size: 0,
        };
        let selected = select_missing_inputs(
            &[parent_path, closure_path(present), closure_path(dependency)],
            &remote,
        )
        .expect("missing input order resolves");
        assert_eq!(selected[0].store_path, dependency);
        assert_eq!(selected[1].store_path, parent);
    }

    #[test]
    fn rejects_missing_input_reference_cycles() {
        let first = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-first";
        let second = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-second";
        let mut first_path = closure_path(first);
        first_path.references = vec![second.into()];
        let mut second_path = closure_path(second);
        second_path.references = vec![first.into()];
        let remote = WorkerMissingPaths {
            will_build: Vec::new(),
            will_substitute: Vec::new(),
            unknown: vec![first.as_bytes().to_vec(), second.as_bytes().to_vec()],
            download_size: 0,
            nar_size: 0,
        };
        let error = select_missing_inputs(&[first_path, second_path], &remote)
            .expect_err("cyclic missing inputs reject before transfer");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(
            error.to_string(),
            "static SSH build inputs contain a reference cycle"
        );
    }

    #[test]
    fn reference_order_uses_first_eligible_original_index() {
        let paths = vec![
            (0, vec![0, 2, 2, 99]),
            (1, vec![3]),
            (2, vec![]),
            (3, vec![]),
        ];
        let ordered =
            order_by_references(paths, |entry| &entry.0, |entry| &entry.1, "cycle").unwrap();
        assert_eq!(
            ordered.iter().map(|entry| entry.0).collect::<Vec<_>>(),
            [2, 0, 3, 1]
        );
    }

    #[test]
    fn reference_order_releases_duplicate_paths_only_once() {
        let paths = vec![(0, vec![1, 1]), (1, vec![]), (1, vec![2]), (2, vec![])];
        let ordered =
            order_by_references(paths, |entry| &entry.0, |entry| &entry.1, "cycle").unwrap();
        assert_eq!(
            ordered.iter().map(|entry| entry.0).collect::<Vec<_>>(),
            [1, 0, 2, 1]
        );
    }

    #[test]
    fn reference_order_matches_first_eligible_scan_for_all_three_path_graphs() {
        for edges in 0..(1 << 9) {
            let paths = (0..3)
                .map(|index| {
                    (
                        index,
                        (0..3)
                            .filter(|reference| edges & (1 << (3 * index + reference)) != 0)
                            .collect::<Vec<_>>(),
                    )
                })
                .collect::<Vec<_>>();
            let mut pending = paths.clone();
            let mut imported = Vec::new();
            while let Some(index) = pending.iter().position(|(path, references)| {
                references
                    .iter()
                    .all(|reference| reference == path || imported.contains(reference))
            }) {
                imported.push(pending.remove(index).0);
            }
            let actual = order_by_references(paths, |entry| &entry.0, |entry| &entry.1, "cycle");
            if pending.is_empty() {
                assert_eq!(
                    actual
                        .unwrap()
                        .iter()
                        .map(|entry| entry.0)
                        .collect::<Vec<_>>(),
                    imported
                );
            } else {
                let error = actual.unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::InvalidData);
                assert_eq!(error.to_string(), "cycle");
            }
        }
    }

    #[test]
    fn reference_order_visits_each_entry_once_on_reverse_chain() {
        let count = 5000;
        let paths = (0..count)
            .map(|index| {
                (
                    index,
                    if index + 1 < count {
                        vec![index + 1]
                    } else {
                        vec![]
                    },
                )
            })
            .collect();
        let visits = std::cell::Cell::new(0_usize);
        let started = Instant::now();
        let ordered = order_by_references(
            paths,
            |entry| &entry.0,
            |entry| {
                visits.set(visits.get() + 1);
                &entry.1
            },
            "cycle",
        )
        .unwrap();
        eprintln!(
            "reference_order reverse_chain nodes={count} reference_visits={} elapsed_us={}",
            visits.get(),
            started.elapsed().as_micros()
        );
        assert_eq!(
            ordered.iter().map(|entry| entry.0).collect::<Vec<_>>(),
            (0..count).rev().collect::<Vec<_>>()
        );
        assert_eq!(visits.get(), count, "reference lists must not be rescanned");
    }

    #[test]
    fn forwards_all_queued_logs() {
        let (sender, receiver) = std::sync::mpsc::sync_channel(2);
        sender.send(b"first\n".to_vec()).expect("first log queues");
        sender.send(b"last\n".to_vec()).expect("last log queues");
        let mut forwarded = Vec::new();

        forward_logs(&receiver, &mut |chunk| {
            forwarded.extend_from_slice(chunk);
            Ok(())
        })
        .expect("logs forward");

        assert_eq!(forwarded, b"first\nlast\n");
    }

    #[test]
    fn log_delivery_yields_when_producer_replenishes_queue() {
        let (sender, receiver) = std::sync::mpsc::sync_channel(MAXIMUM_QUEUED_BUILD_LOG_CHUNKS);
        sender.send(vec![1]).unwrap();
        let mut forwarded = 0;
        forward_logs(&receiver, &mut |_| {
            forwarded += 1;
            if forwarded < 100 {
                sender.try_send(vec![1]).unwrap();
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(forwarded, MAXIMUM_QUEUED_BUILD_LOG_CHUNKS);
        assert!(receiver.try_recv().is_ok());
    }

    #[test]
    fn stages_only_paths_reported_missing_by_remote_store() {
        let present = "/nix/store/00000000000000000000000000000000-present";
        let missing = "/nix/store/11111111111111111111111111111111-missing";
        let closure = vec![closure_path(present), closure_path(missing)];
        let remote = WorkerMissingPaths {
            will_build: Vec::new(),
            will_substitute: Vec::new(),
            unknown: vec![missing.as_bytes().to_vec()],
            download_size: 0,
            nar_size: 0,
        };

        let selected = select_missing_inputs(&closure, &remote).expect("missing inputs select");

        assert_eq!(
            selected
                .iter()
                .map(|path| path.store_path.as_str())
                .collect::<Vec<_>>(),
            vec![missing]
        );
    }
}

#[cfg(test)]
#[path = "static_ssh/input_tests.rs"]
mod input_tests;
