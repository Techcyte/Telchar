//! Connects to the configured gateway Nix daemon and negotiates a typed worker-protocol profile.

use std::ffi::OsStr;
use std::fmt;
use std::io;
use std::net::Shutdown;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

use nix_worker_protocol::{
    AddToStoreNarInfo, BuildDerivationClientRequest, WorkerBuildResult, WorkerClient,
    WorkerClientProfile, WorkerMissingPaths, WorkerPathInfo,
};

const OPERATION_TIMEOUT: Duration = Duration::from_secs(30);
const TRANSFER_OPERATION_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const BUILD_OPERATION_TIMEOUT: Duration = Duration::from_secs(60 * 60);
const CONNECTION_ERROR: &str = "gateway Nix daemon connection failed";

#[derive(Clone, Eq, PartialEq)]
pub struct GatewayStoreEndpoint {
    socket_path: PathBuf,
}

impl GatewayStoreEndpoint {
    pub fn parse(value: &str) -> io::Result<Self> {
        Self::parse_os(OsStr::new(value))
    }

    pub fn parse_os(value: &OsStr) -> io::Result<Self> {
        const PREFIX: &[u8] = b"unix://";
        let value = value.to_str().ok_or_else(connection_error)?.as_bytes();
        let path = value.strip_prefix(PREFIX).ok_or_else(connection_error)?;
        if path.len() <= 1
            || path[0] != b'/'
            || path.starts_with(b"//")
            || path.contains(&b'?')
            || path.contains(&b'#')
            || path.contains(&0)
        {
            return Err(connection_error());
        }
        Ok(Self {
            socket_path: PathBuf::from(OsStr::from_bytes(path)),
        })
    }
}

impl fmt::Display for GatewayStoreEndpoint {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unix://{}", self.socket_path.display())
    }
}

impl fmt::Debug for GatewayStoreEndpoint {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GatewayStoreEndpoint")
            .finish_non_exhaustive()
    }
}

pub struct GatewayStoreConnection {
    client: WorkerClient<UnixStream>,
    shutdown_stream: UnixStream,
}

impl GatewayStoreConnection {
    pub fn connect(endpoint: &GatewayStoreEndpoint) -> io::Result<Self> {
        Self::connect_with_timeout(endpoint, OPERATION_TIMEOUT)
    }

    pub fn connect_for_transfer(endpoint: &GatewayStoreEndpoint) -> io::Result<Self> {
        Self::connect_with_timeout(endpoint, TRANSFER_OPERATION_TIMEOUT)
    }

    pub fn connect_for_build(endpoint: &GatewayStoreEndpoint) -> io::Result<Self> {
        Self::connect_with_timeout(endpoint, BUILD_OPERATION_TIMEOUT)
    }

    #[doc(hidden)]
    #[tracing::instrument(level = "trace", skip_all)]
    pub fn connect_with_timeout(
        endpoint: &GatewayStoreEndpoint,
        timeout: Duration,
    ) -> io::Result<Self> {
        Self::connect_with_shutdown(endpoint, timeout, &mut |_| Ok(()), &mut || false)
    }

    pub(crate) fn connect_with_shutdown(
        endpoint: &GatewayStoreEndpoint,
        timeout: Duration,
        connected: &mut dyn FnMut(UnixStream) -> io::Result<()>,
        stopped: &mut dyn FnMut() -> bool,
    ) -> io::Result<Self> {
        if timeout.is_zero() {
            return Err(connection_error());
        }
        let deadline = std::time::Instant::now() + timeout;
        let connecting = tracing::enabled!(tracing::Level::TRACE).then(std::time::Instant::now);
        let stream = super::telemetry::run("connect", || {
            connect_socket(endpoint, deadline, connected, stopped)
        });
        tracing::trace!(
            event = "store.daemon.connected",
            elapsed_us = connecting.map(|start| start.elapsed().as_micros() as u64),
            success = stream.is_ok()
        );
        let stream = stream.map_err(|error| operation_error("connect", error))?;
        stream
            .set_read_timeout(Some(timeout))
            .map_err(|_| connection_error())?;
        stream
            .set_write_timeout(Some(timeout))
            .map_err(|_| connection_error())?;
        let shutdown_stream = stream.try_clone().map_err(|_| connection_error())?;
        let handshaking = tracing::enabled!(tracing::Level::TRACE).then(std::time::Instant::now);
        let client = super::telemetry::run("handshake", || WorkerClient::connect(stream));
        tracing::trace!(
            event = "store.daemon.handshake",
            elapsed_us = handshaking.map(|start| start.elapsed().as_micros() as u64),
            success = client.is_ok()
        );
        match client {
            Ok(client) => Ok(Self {
                client,
                shutdown_stream,
            }),
            Err(error) => {
                let _ = shutdown_stream.shutdown(Shutdown::Both);
                Err(operation_error("handshake", error))
            }
        }
    }

    pub fn profile(&self) -> &WorkerClientProfile {
        self.client.profile()
    }

    pub fn add_temporary_root(&mut self, path: &[u8]) -> io::Result<()> {
        self.client
            .add_temporary_root(path)
            .map_err(|error| operation_error("add-temporary-root", error))
    }

    pub fn is_valid_path(&mut self, path: &[u8]) -> io::Result<bool> {
        super::telemetry::run("is_valid_path", || {
            self.client
                .is_valid_path(path)
                .map_err(|error| operation_error("is-valid-path", error))
        })
    }

    #[tracing::instrument(level = "trace", skip_all, fields(path_count = paths.len(), substitute))]
    pub fn query_valid_paths(
        &mut self,
        paths: &[Vec<u8>],
        substitute: bool,
    ) -> io::Result<Vec<Vec<u8>>> {
        let querying = tracing::enabled!(tracing::Level::TRACE).then(std::time::Instant::now);
        let result = super::telemetry::run("query_valid_paths", || {
            self.client
                .query_valid_paths(paths, substitute)
                .map_err(|error| operation_error("query-valid-paths", error))
        });
        tracing::trace!(
            event = "store.daemon.query_valid_paths",
            elapsed_us = querying.map(|start| start.elapsed().as_micros() as u64),
            success = result.is_ok(),
            valid_count = result.as_ref().ok().map(Vec::len)
        );
        result
    }

    pub fn query_path_info(&mut self, path: &[u8]) -> io::Result<Option<WorkerPathInfo>> {
        let started = std::time::Instant::now();
        let result = super::telemetry::run("query_path_info", || {
            self.client
                .query_path_info(path)
                .map_err(|error| operation_error("query-path-info", error))
        });
        tracing::debug!(
            event = "store.daemon.query_path_info.completed",
            elapsed_us = started.elapsed().as_micros() as u64,
            success = result.is_ok(),
            valid = result.as_ref().ok().map(Option::is_some)
        );
        result
    }

    pub fn query_missing(&mut self, targets: &[Vec<u8>]) -> io::Result<WorkerMissingPaths> {
        super::telemetry::run("query_missing", || {
            self.client
                .query_missing(targets)
                .map_err(|error| operation_error("query-missing", error))
        })
    }

    pub fn build_paths_with_results(
        endpoint: &GatewayStoreEndpoint,
        targets: &[Vec<u8>],
    ) -> io::Result<()> {
        let mut connection = Self::connect_with_timeout(endpoint, BUILD_OPERATION_TIMEOUT)?;
        super::telemetry::run("build_paths_with_results", || {
            connection.client.build_paths_with_results(targets)
        })
        .map_err(|error| {
            nix_worker_protocol::build_paths_failure_phase(&error)
                .map(|phase| {
                    crate::store::export::dependency_realization_error_with_result(
                        phase,
                        nix_worker_protocol::build_paths_failure_result(&error),
                    )
                })
                .unwrap_or_else(|| {
                    io::Error::other("gateway Nix daemon dependency realization failed")
                })
        })
    }

    pub fn ensure_path(&mut self, path: &[u8]) -> io::Result<()> {
        super::telemetry::run("ensure_path", || {
            self.client
                .ensure_path(path)
                .map_err(|error| operation_error("ensure-path", error))
        })
    }

    pub fn build_derivation(
        &mut self,
        request: &BuildDerivationClientRequest<'_>,
        logs: &mut dyn FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<WorkerBuildResult> {
        self.build_derivation_with_policy(
            request,
            crate::service::config::OutputSubstitution::ForceOn,
            logs,
        )
    }

    pub fn build_derivation_with_policy(
        &mut self,
        request: &BuildDerivationClientRequest<'_>,
        policy: crate::service::config::OutputSubstitution,
        logs: &mut dyn FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<WorkerBuildResult> {
        // Inputs are prepared first. Build-connection roots survive until this connection closes.
        for path in request.input_sources {
            self.add_temporary_root(path)?;
        }
        let valid = self.query_valid_paths(request.input_sources, false)?;
        let valid = valid
            .iter()
            .map(Vec::as_slice)
            .collect::<std::collections::BTreeSet<_>>();
        if request
            .input_sources
            .iter()
            .any(|path| !valid.contains(path.as_slice()))
        {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "prepared build input is unavailable",
            ));
        }
        super::telemetry::run("set_options", || {
            self.client.set_options(&policy.worker_options())
        })
        .map_err(|_| io::Error::other("gateway Nix daemon execution options failed"))?;
        super::telemetry::run("build_derivation", || {
            self.client.build_derivation(request, logs)
        })
        .map_err(|error| {
            let message = error.to_string();
            let diagnostic = message
                .strip_prefix("Nix daemon BuildDerivation ")
                .map(str::to_owned)
                .unwrap_or_else(|| format!("operation failed: {message}"));
            io::Error::other(format!("gateway Nix daemon BuildDerivation {diagnostic}"))
        })
    }

    pub fn shutdown_handle(&self) -> io::Result<UnixStream> {
        self.shutdown_stream
            .try_clone()
            .map_err(|_| connection_error())
    }

    pub fn nar_from_path(
        &mut self,
        path: &[u8],
        nar_size: u64,
        sink: &mut dyn io::Write,
    ) -> io::Result<()> {
        self.set_operation_timeout(TRANSFER_OPERATION_TIMEOUT)?;
        let started = std::time::Instant::now();
        let result = super::telemetry::run("nar_from_path", || {
            let mut sink = telchar_telemetry::TransferIo::new(
                sink,
                telchar_telemetry::TransferSide::Destination,
            );
            self.client.nar_from_path(path, nar_size, &mut sink)
        })
        .map_err(|error| {
            let message = error.to_string();
            let phase = message
                .strip_prefix("Nix daemon NarFromPath ")
                .unwrap_or("operation failed");
            io::Error::other(format!("gateway Nix daemon NarFromPath {phase}"))
        });
        tracing::debug!(
            event = "store.daemon.nar_from_path.completed",
            nar_size,
            elapsed_us = started.elapsed().as_micros() as u64,
            success = result.is_ok()
        );
        result
    }

    pub fn add_to_store_nar(
        &mut self,
        info: &AddToStoreNarInfo<'_>,
        source: &mut dyn io::Read,
        repair: bool,
        dont_check_signatures: bool,
    ) -> io::Result<()> {
        self.set_operation_timeout(TRANSFER_OPERATION_TIMEOUT)?;
        super::telemetry::run("add_to_store_nar", || {
            let mut source =
                telchar_telemetry::TransferIo::new(source, telchar_telemetry::TransferSide::Source);
            self.client
                .add_to_store_nar(info, &mut source, repair, dont_check_signatures)
        })
        .map_err(|error| {
            let message = error.to_string();
            let phase = message
                .strip_prefix("Nix daemon AddToStoreNar ")
                .unwrap_or("operation failed");
            io::Error::other(format!("gateway Nix daemon AddToStoreNar {phase}"))
        })
    }

    fn set_operation_timeout(&self, timeout: Duration) -> io::Result<()> {
        self.shutdown_stream
            .set_read_timeout(Some(timeout))
            .map_err(|_| connection_error())?;
        self.shutdown_stream
            .set_write_timeout(Some(timeout))
            .map_err(|_| connection_error())
    }
}

impl Drop for GatewayStoreConnection {
    fn drop(&mut self) {
        let _ = self.shutdown_stream.shutdown(Shutdown::Both);
    }
}

/// Nonblocking connect bounds even a full listener backlog by the substitution deadline.
pub(super) fn connect_until(
    endpoint: &GatewayStoreEndpoint,
    deadline: std::time::Instant,
) -> io::Result<UnixStream> {
    connect_socket(endpoint, deadline, &mut |_| Ok(()), &mut || false)
}

fn connect_socket(
    endpoint: &GatewayStoreEndpoint,
    deadline: std::time::Instant,
    connected: &mut dyn FnMut(UnixStream) -> io::Result<()>,
    stopped: &mut dyn FnMut() -> bool,
) -> io::Result<UnixStream> {
    use rustix::net::{
        AddressFamily, SocketAddrUnix, SocketFlags, SocketType, connect, socket_with,
    };
    let fd = socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
        None,
    )?;
    let address = SocketAddrUnix::new(&endpoint.socket_path)?;
    let stream = UnixStream::from(fd);
    connected(stream.try_clone()?)?;
    loop {
        if stopped() {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "daemon connection stopped",
            ));
        }
        if std::time::Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "daemon connection timed out",
            ));
        }
        match connect(&stream, &address) {
            Ok(()) => break,
            // Linux AF_UNIX has no pending connection when the accept queue is full.
            Err(rustix::io::Errno::AGAIN) => std::thread::sleep(Duration::from_millis(1)),
            Err(error) => return Err(error.into()),
        }
    }
    // Shutdown of an unconnected socket may not affect a subsequent connect.
    if stopped() {
        let _ = stream.shutdown(Shutdown::Both);
        return Err(io::Error::new(
            io::ErrorKind::ConnectionAborted,
            "daemon connection stopped",
        ));
    }
    stream.set_nonblocking(false)?;
    Ok(stream)
}

fn operation_error(operation: &'static str, error: io::Error) -> io::Error {
    tracing::warn!(
        event = "store.daemon.operation_failed",
        operation,
        error_kind = ?error.kind(),
        raw_os_error = error.raw_os_error(),
        "gateway Nix daemon operation failed"
    );
    io::Error::new(error.kind(), CONNECTION_ERROR)
}

fn connection_error() -> io::Error {
    io::Error::other(CONNECTION_ERROR)
}
