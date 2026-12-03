//! Streams verified gateway-store NARs and checks registered metadata against admitted output expectations.

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use base64::Engine;

use crate::store::daemon::{GatewayStoreConnection, GatewayStoreEndpoint};
use crate::store::nar::stage_nar;
use crate::store::promotion::RegisteredPathInfo;

const MAXIMUM_SUBPROCESS_OUTPUT_BYTES: usize = 64 * 1024;

#[derive(Debug)]
struct DependencyRealizationFailure {
    phase: nix_worker_protocol::BuildPathsFailurePhase,
    result: Option<nix_worker_protocol::BuildPathsFailureResult>,
}

impl std::fmt::Display for DependencyRealizationFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("gateway Nix daemon dependency realization failed")
    }
}

impl std::error::Error for DependencyRealizationFailure {}

pub fn dependency_realization_error(
    phase: nix_worker_protocol::BuildPathsFailurePhase,
) -> io::Error {
    dependency_realization_error_with_result(phase, None)
}

pub fn dependency_realization_error_with_result(
    phase: nix_worker_protocol::BuildPathsFailurePhase,
    result: Option<nix_worker_protocol::BuildPathsFailureResult>,
) -> io::Error {
    io::Error::other(DependencyRealizationFailure { phase, result })
}

pub fn dependency_realization_failure_phase(
    error: &io::Error,
) -> Option<nix_worker_protocol::BuildPathsFailurePhase> {
    error
        .get_ref()
        .and_then(|error| error.downcast_ref::<DependencyRealizationFailure>())
        .map(|failure| failure.phase)
}

pub fn dependency_realization_failure_result(
    error: &io::Error,
) -> Option<nix_worker_protocol::BuildPathsFailureResult> {
    error
        .get_ref()
        .and_then(|error| error.downcast_ref::<DependencyRealizationFailure>())
        .and_then(|failure| failure.result.clone())
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct StoreExportRequest {
    pub version: u32,
    pub store_uri: String,
    pub path: PathBuf,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VerifiedStoreExport {
    pub metadata: RegisteredPathInfo,
    pub nar_hash: [u8; 32],
    pub nar_size: u64,
}

pub trait TemporaryRoots {
    fn retain(&mut self, path: &[u8]) -> io::Result<()>;
}

impl TemporaryRoots for GatewayStoreConnection {
    fn retain(&mut self, path: &[u8]) -> io::Result<()> {
        self.add_temporary_root(path)
    }
}

pub trait StoreExportBackend: Send {
    fn store_uri(&self) -> &str;
    fn temporary_roots(&self) -> io::Result<Box<dyn TemporaryRoots>> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "temporary store roots are unavailable",
        ))
    }
    /// Stateless backends have no transport to discard. Stateful backends release it here.
    fn discard_connection(&mut self) {}
    fn build_paths_with_results(&mut self, _targets: &[Vec<u8>]) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "store dependency realization is unavailable",
        ))
    }
    fn query_path_info(&mut self, path: &Path) -> io::Result<RegisteredPathInfo>;
    fn read_derivations(&mut self, paths: &[PathBuf]) -> io::Result<Vec<io::Result<Vec<u8>>>> {
        Ok(paths
            .iter()
            .map(|path| load_stored_derivation(path, 16 * 1024 * 1024, self))
            .collect())
    }
    fn query_valid_paths(
        &mut self,
        paths: &[Vec<u8>],
    ) -> io::Result<std::collections::BTreeSet<Vec<u8>>> {
        let mut valid = std::collections::BTreeSet::new();
        for path in paths {
            let decoded = Path::new(std::str::from_utf8(path).map_err(io::Error::other)?);
            match self.query_path_info(decoded) {
                Ok(_) => {
                    valid.insert(path.clone());
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        Ok(valid)
    }
    fn export_nar(
        &mut self,
        request: &StoreExportRequest,
        nar_size: u64,
        sink: &mut dyn Write,
    ) -> io::Result<()>;
}

pub struct UnavailableStoreExportBackend;

impl StoreExportBackend for UnavailableStoreExportBackend {
    fn store_uri(&self) -> &str {
        ""
    }

    fn query_path_info(&mut self, _path: &Path) -> io::Result<RegisteredPathInfo> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "store export is unavailable",
        ))
    }

    fn export_nar(
        &mut self,
        _request: &StoreExportRequest,
        _nar_size: u64,
        _sink: &mut dyn Write,
    ) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "store export is unavailable",
        ))
    }
}

pub fn backend_from_environment() -> io::Result<Box<dyn StoreExportBackend>> {
    #[cfg(debug_assertions)]
    if let Some(helper) = std::env::var_os("TELCHAR_TEST_EXPORT_HELPER") {
        let store_uri = std::env::var("TELCHAR_GATEWAY_STORE_URI").map_err(|_| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "gateway store endpoint is not configured",
            )
        })?;
        let nix = std::env::var_os("TELCHAR_NIX").ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "Nix executable is not configured")
        })?;
        return Ok(Box::new(NixStoreExportBackend::new(
            helper,
            store_uri,
            [("TELCHAR_NIX".to_owned(), nix.to_string_lossy().into_owned())],
        )));
    }
    let Some(value) = std::env::var_os("TELCHAR_GATEWAY_STORE_URI") else {
        return Ok(Box::new(UnavailableStoreExportBackend));
    };
    let endpoint = GatewayStoreEndpoint::parse_os(&value)?;
    Ok(Box::new(GatewayStoreExportBackend::new(endpoint)))
}

pub struct GatewayStoreExportBackend {
    endpoint: GatewayStoreEndpoint,
    connection: Option<GatewayStoreConnection>,
    readers: Vec<GatewayStoreExportBackend>,
}

impl GatewayStoreExportBackend {
    pub fn new(endpoint: GatewayStoreEndpoint) -> Self {
        Self {
            endpoint,
            connection: None,
            readers: Vec::new(),
        }
    }

    fn with_connection<T>(
        &mut self,
        operation: impl FnOnce(&mut GatewayStoreConnection) -> io::Result<T>,
    ) -> io::Result<T> {
        let started = std::time::Instant::now();
        let reused = self.connection.is_some();
        let mut connection = match self.connection.take() {
            Some(connection) => connection,
            None => GatewayStoreConnection::connect(&self.endpoint)?,
        };
        tracing::debug!(
            event = "store.export.connection.acquired",
            reused,
            elapsed_us = started.elapsed().as_micros() as u64
        );
        // Failed operations cannot leave a reusable protocol stream and are never replayed.
        let value = operation(&mut connection)?;
        self.connection = Some(connection);
        Ok(value)
    }
}

impl StoreExportBackend for GatewayStoreExportBackend {
    fn read_derivations(&mut self, paths: &[PathBuf]) -> io::Result<Vec<io::Result<Vec<u8>>>> {
        while self.readers.len() < paths.len() {
            self.readers.push(Self::new(self.endpoint.clone()));
        }
        let span = tracing::Span::current();
        std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(paths.len());
            for (path, backend) in paths.iter().zip(&mut self.readers) {
                let span = span.clone();
                handles.push(scope.spawn(move || {
                    let _entered = span.enter();
                    let started = std::time::Instant::now();
                    let result = load_stored_derivation(path, 16 * 1024 * 1024, backend);
                    tracing::debug!(
                        event = "gateway.stored_graph.read_worker_completed",
                        elapsed_us = started.elapsed().as_micros() as u64,
                        success = result.is_ok()
                    );
                    result
                }));
            }
            handles
                .into_iter()
                .map(|handle| {
                    handle
                        .join()
                        .map_err(|_| io::Error::other("stored graph read worker panicked"))
                })
                .collect()
        })
    }

    fn query_valid_paths(
        &mut self,
        paths: &[Vec<u8>],
    ) -> io::Result<std::collections::BTreeSet<Vec<u8>>> {
        self.with_connection(|connection| connection.query_valid_paths(paths, false))
            .map(|paths| paths.into_iter().collect())
    }

    fn temporary_roots(&self) -> io::Result<Box<dyn TemporaryRoots>> {
        Ok(Box::new(GatewayStoreConnection::connect(&self.endpoint)?))
    }

    fn discard_connection(&mut self) {
        self.connection = None;
    }

    fn store_uri(&self) -> &str {
        "configured-gateway-daemon"
    }

    fn build_paths_with_results(&mut self, targets: &[Vec<u8>]) -> io::Result<()> {
        GatewayStoreConnection::build_paths_with_results(&self.endpoint, targets)
    }

    fn query_path_info(&mut self, path: &Path) -> io::Result<RegisteredPathInfo> {
        let started = std::time::Instant::now();
        let result = self
            .with_connection(|connection| {
                connection.query_path_info(path.as_os_str().as_encoded_bytes())
            })
            .and_then(|info| {
                let info = info.ok_or_else(|| {
                    io::Error::new(io::ErrorKind::NotFound, "registered path omitted")
                })?;
                Ok(RegisteredPathInfo {
                    signatures: info.signatures().to_vec(),
                    path: path.to_path_buf(),
                    nar_hash: parse_sha256_hex(info.nar_hash_hex())?,
                    nar_size: info.nar_size(),
                    references: info
                        .references()
                        .iter()
                        .map(|reference| {
                            PathBuf::from(String::from_utf8_lossy(reference).into_owned())
                        })
                        .collect(),
                    deriver: info.deriver().map(|deriver| {
                        PathBuf::from(String::from_utf8_lossy(deriver).into_owned())
                    }),
                    content_address: info
                        .content_address()
                        .map(|address| String::from_utf8_lossy(address).into_owned()),
                })
            });
        tracing::debug!(
            event = "store.export.query_path_info.completed",
            elapsed_us = started.elapsed().as_micros() as u64,
            success = result.is_ok()
        );
        result
    }

    fn export_nar(
        &mut self,
        request: &StoreExportRequest,
        nar_size: u64,
        sink: &mut dyn Write,
    ) -> io::Result<()> {
        let started = std::time::Instant::now();
        let result = self.with_connection(|connection| {
            connection.nar_from_path(request.path.as_os_str().as_encoded_bytes(), nar_size, sink)
        });
        tracing::debug!(
            event = "store.export.nar.completed",
            nar_size,
            elapsed_us = started.elapsed().as_micros() as u64,
            success = result.is_ok()
        );
        result
    }
}

pub struct NixStoreExportBackend {
    environment: Vec<(String, String)>,
    helper: PathBuf,
    store_uri: String,
}

impl NixStoreExportBackend {
    pub fn new(
        helper: impl Into<PathBuf>,
        store_uri: impl Into<String>,
        environment: impl IntoIterator<Item = (String, String)>,
    ) -> Self {
        Self {
            environment: environment.into_iter().collect(),
            helper: helper.into(),
            store_uri: store_uri.into(),
        }
    }
}

impl StoreExportBackend for NixStoreExportBackend {
    fn store_uri(&self) -> &str {
        &self.store_uri
    }

    fn query_path_info(&mut self, path: &Path) -> io::Result<RegisteredPathInfo> {
        let nix = self
            .environment
            .iter()
            .find_map(|(name, value)| (name == "TELCHAR_NIX").then_some(value.as_str()))
            .unwrap_or("nix");
        let mut command = std::process::Command::new(nix);
        command
            .envs(self.environment.iter().cloned())
            .args([
                "--extra-experimental-features",
                "nix-command",
                "--store",
                &self.store_uri,
                "path-info",
                "--json",
            ])
            .arg(path)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let output = run_bounded_command(command)?;
        if output.exceeded_limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "registered path-info query output exceeds limit",
            ));
        }
        if !output.status.success() {
            let diagnostic = String::from_utf8_lossy(&output.stderr);
            let kind = if diagnostic.contains("is not valid")
                || diagnostic.contains("path-info command failed")
                || diagnostic.contains("No such file or directory")
            {
                io::ErrorKind::NotFound
            } else {
                io::ErrorKind::Other
            };
            return Err(io::Error::new(kind, diagnostic.trim().to_owned()));
        }
        let entries: std::collections::BTreeMap<String, StorePathJson> =
            serde_json::from_slice(&output.stdout).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid registered path-info JSON",
                )
            })?;
        let info = entries
            .get(path.to_string_lossy().as_ref())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "registered path omitted"))?;
        Ok(RegisteredPathInfo {
            signatures: info
                .signatures
                .iter()
                .map(|value| value.as_bytes().to_vec())
                .collect(),
            path: path.to_path_buf(),
            nar_hash: parse_sha256_sri(&info.nar_hash)?,
            nar_size: info.nar_size,
            references: info.references.clone(),
            deriver: info.deriver.clone(),
            content_address: info.ca.clone(),
        })
    }

    fn export_nar(
        &mut self,
        request: &StoreExportRequest,
        _nar_size: u64,
        sink: &mut dyn Write,
    ) -> io::Result<()> {
        let mut command = std::process::Command::new(&self.helper);
        configure_child_lifecycle(&mut command);
        command
            .envs(self.environment.iter().cloned())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let child = command.spawn()?;
        let mut child = ExportChild::new(child);
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("export helper stdin not configured"))?;
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("export helper stdout not configured"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| io::Error::other("export helper stderr not configured"))?;
        let stderr_reader = std::thread::spawn(move || drain_bounded(stderr));
        let request_result = serde_json::to_writer(&mut stdin, request)
            .map_err(io::Error::other)
            .and_then(|_| stdin.flush());
        if let Err(error) = request_result {
            child.kill_and_reap();
            let _ = stderr_reader.join();
            return Err(error);
        }
        drop(stdin);

        if let Err(error) = io::copy(&mut stdout, sink).map(|_| ()) {
            child.kill_and_reap();
            let _ = stderr_reader.join();
            return Err(error);
        }
        let status = child.wait()?;
        let (_, exceeded) = stderr_reader
            .join()
            .map_err(|_| io::Error::other("export helper stderr reader panicked"))??;
        if exceeded {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "export helper output exceeds limit",
            ));
        }
        if !status.success() {
            return Err(io::Error::other("export helper failed"));
        }
        Ok(())
    }
}

struct ExportChild {
    child: Option<std::process::Child>,
}

impl ExportChild {
    fn new(child: std::process::Child) -> Self {
        Self { child: Some(child) }
    }

    fn kill_and_reap(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn wait(&mut self) -> io::Result<std::process::ExitStatus> {
        let mut child = self
            .child
            .take()
            .ok_or_else(|| io::Error::other("export helper already reaped"))?;
        child.wait()
    }
}

impl std::ops::Deref for ExportChild {
    type Target = std::process::Child;

    fn deref(&self) -> &Self::Target {
        self.child.as_ref().expect("export helper available")
    }
}

impl std::ops::DerefMut for ExportChild {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.child.as_mut().expect("export helper available")
    }
}

impl Drop for ExportChild {
    fn drop(&mut self) {
        self.kill_and_reap();
    }
}

pub fn query_path_info(
    path: &Path,
    backend: &mut (impl StoreExportBackend + ?Sized),
) -> io::Result<Option<RegisteredPathInfo>> {
    match backend.query_path_info(path) {
        Ok(info) => Ok(Some(info)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub fn load_stored_derivation(
    path: &Path,
    maximum_contents: u64,
    backend: &mut (impl StoreExportBackend + ?Sized),
) -> io::Result<Vec<u8>> {
    let result = load_stored_derivation_inner(path, maximum_contents, backend);
    if result.is_err() {
        backend.discard_connection();
    }
    result
}

fn load_stored_derivation_inner(
    path: &Path,
    maximum_contents: u64,
    backend: &mut (impl StoreExportBackend + ?Sized),
) -> io::Result<Vec<u8>> {
    if path.extension().and_then(std::ffi::OsStr::to_str) != Some("drv") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "stored derivation path must end in .drv",
        ));
    }
    let metadata = backend
        .query_path_info(path)
        .map_err(|error| io::Error::other(format!("path info query failed: {error}")))?;
    let request = StoreExportRequest {
        version: 1,
        store_uri: backend.store_uri().to_owned(),
        path: path.to_path_buf(),
    };
    let (sender, receiver) = std::sync::mpsc::sync_channel(0);
    let (acknowledgement, result) = std::sync::mpsc::sync_channel(1);
    let reader = ExportReader {
        receiver,
        acknowledgement,
        pending: None,
        offset: 0,
    };
    let mut writer = ExportWriter { sender, result };
    let contents = std::thread::scope(|scope| {
        let export =
            scope.spawn(move || backend.export_nar(&request, metadata.nar_size, &mut writer));
        let parsed = crate::store::nar::read_regular_nar_with_fingerprint(reader, maximum_contents);
        let exported = export
            .join()
            .map_err(|_| io::Error::other("export backend thread panicked"))?;
        match parsed {
            Err(error) => Err(error),
            Ok((contents, fingerprint)) => {
                exported?;
                Ok((contents, fingerprint))
            }
        }
    })?;
    let (contents, fingerprint) = contents;
    if fingerprint.sha256 != metadata.nar_hash {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "exported derivation NAR hash mismatch",
        ));
    }
    if fingerprint.size != metadata.nar_size {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "exported derivation NAR size mismatch",
        ));
    }
    Ok(contents)
}

pub fn export_verified_nar(
    path: &Path,
    sink: &mut impl Write,
    backend: &mut (impl StoreExportBackend + ?Sized),
) -> io::Result<VerifiedStoreExport> {
    let limits = crate::service::transfer_limits::TransferLimits::from_environment()?;
    let mut session =
        crate::service::transfer_limits::TransferBudget::new(limits.maximum_outbound_session_bytes);
    let rates = crate::service::transfer_limits::RateAdmissionState::new(&limits);
    export_verified_nar_with_limits_and_rate(path, sink, backend, &limits, &mut session, &rates)
}

pub fn export_verified_nar_with_limits(
    path: &Path,
    sink: &mut impl Write,
    backend: &mut (impl StoreExportBackend + ?Sized),
    limits: &crate::service::transfer_limits::TransferLimits,
    session: &mut crate::service::transfer_limits::TransferBudget,
) -> io::Result<VerifiedStoreExport> {
    let rates = crate::service::transfer_limits::RateAdmissionState::new(limits);
    export_verified_nar_with_limits_and_rate(path, sink, backend, limits, session, &rates)
}

pub fn export_verified_nar_with_limits_and_rate(
    path: &Path,
    sink: &mut impl Write,
    backend: &mut (impl StoreExportBackend + ?Sized),
    limits: &crate::service::transfer_limits::TransferLimits,
    session: &mut crate::service::transfer_limits::TransferBudget,
    rates: &crate::service::transfer_limits::RateAdmissionState,
) -> io::Result<VerifiedStoreExport> {
    let started = std::time::Instant::now();
    crate::service::metrics::transfer_started("outbound", "store_nar", "gateway_store");
    let mut limited_sink = crate::service::transfer_limits::LimitedWriter::with_rate(
        sink,
        limits.maximum_object_bytes,
        session,
        rates.clone(),
    );
    let result = verify_exported_nar(path, &mut limited_sink, backend);
    match &result {
        Ok(exported) => crate::service::metrics::transfer_finished(
            "outbound",
            "store_nar",
            "gateway_store",
            exported.nar_size,
            started.elapsed(),
        ),
        Err(error) => crate::service::metrics::transfer_failed(
            "outbound",
            "store_nar",
            "gateway_store",
            crate::service::metrics::io_failure_class(error),
            started.elapsed(),
        ),
    }
    result
}

pub fn validate_store_output(
    path: &Path,
    backend: &mut (impl StoreExportBackend + ?Sized),
) -> io::Result<RegisteredPathInfo> {
    let mut sink = io::sink();
    verify_exported_nar(path, &mut sink, backend).map(|verified| {
        tracing::info!(
            event = "gateway.output.validated",
            nar_bytes = verified.nar_size,
            "gateway output NAR validated"
        );
        verified.metadata
    })
}

pub fn validate_store_output_content(
    path: &Path,
    expected: Option<&str>,
    backend: &mut (impl StoreExportBackend + ?Sized),
) -> io::Result<RegisteredPathInfo> {
    let (verified, contents) = verify_exported_nar_content(
        path,
        &mut io::sink(),
        backend,
        expected.is_some_and(|address| address.starts_with("fixed:sha256:")),
    )
    .inspect_err(|_| backend.discard_connection())?;
    tracing::info!(
        event = "gateway.output.validated",
        nar_bytes = verified.nar_size,
        "gateway output NAR validated"
    );
    let metadata = verified.metadata;
    validate_content_address(
        metadata.content_address.as_deref(),
        expected,
        metadata.nar_hash,
        contents,
    )?;
    Ok(metadata)
}

pub fn validate_output_nar(
    source: impl Read,
    nar_hash: [u8; 32],
    nar_size: u64,
    actual: Option<&str>,
    expected: Option<&str>,
) -> io::Result<()> {
    let flat = actual.is_none() && expected.is_some_and(|value| value.starts_with("fixed:sha256:"));
    let (fingerprint, contents) = if flat {
        crate::store::nar::hash_regular_nar(source, io::sink())
            .map(|(nar, hash)| (nar, Some(hash)))?
    } else {
        (stage_nar(source, io::sink())?, None)
    };
    if fingerprint.sha256 != nar_hash {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "NAR hash mismatch",
        ));
    }
    if fingerprint.size != nar_size {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "NAR size mismatch",
        ));
    }
    validate_content_address(actual, expected, nar_hash, contents)
}

fn validate_content_address(
    actual: Option<&str>,
    expected: Option<&str>,
    nar_hash: [u8; 32],
    contents: Option<[u8; 32]>,
) -> io::Result<()> {
    if actual == expected {
        return Ok(());
    }
    if actual.is_none() {
        let hash = match expected {
            Some(address) if address.starts_with("fixed:r:sha256:") => {
                Some((address.trim_start_matches("fixed:r:sha256:"), nar_hash))
            }
            Some(address) if address.starts_with("fixed:sha256:") => {
                contents.map(|hash| (address.trim_start_matches("fixed:sha256:"), hash))
            }
            _ => None,
        };
        if hash
            .is_some_and(|(expected, actual)| expected == crate::build::encode_nix_base32(&actual))
        {
            return Ok(());
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "build output content address mismatch",
    ))
}

fn verify_exported_nar(
    path: &Path,
    sink: &mut impl Write,
    backend: &mut (impl StoreExportBackend + ?Sized),
) -> io::Result<VerifiedStoreExport> {
    let result = verify_exported_nar_inner(path, sink, backend);
    if result.is_err() {
        backend.discard_connection();
    }
    result
}

fn verify_exported_nar_inner(
    path: &Path,
    sink: &mut impl Write,
    backend: &mut (impl StoreExportBackend + ?Sized),
) -> io::Result<VerifiedStoreExport> {
    verify_exported_nar_content(path, sink, backend, false).map(|(verified, _)| verified)
}

fn verify_exported_nar_content(
    path: &Path,
    sink: &mut impl Write,
    backend: &mut (impl StoreExportBackend + ?Sized),
    flat: bool,
) -> io::Result<(VerifiedStoreExport, Option<[u8; 32]>)> {
    let metadata = backend
        .query_path_info(path)
        .map_err(|error| io::Error::other(format!("path info query failed: {error}")))?;
    let request = StoreExportRequest {
        version: 1,
        store_uri: backend.store_uri().to_owned(),
        path: path.to_path_buf(),
    };
    // Keep export and verification synchronized one backend write at a time. A production
    // ten-session benchmark with 459 cached outputs found that 64 KiB response coalescing reduced
    // writes by 98.8% but increased the cached wave by 5.7% and total latency by 4.0%; larger writes
    // held the SSH/client flow-control window longer. The rendezvous also bounds unverified bytes
    // and propagates parser or destination failures directly to the exporter.
    let (sender, receiver) = std::sync::mpsc::sync_channel(0);
    let (acknowledgement, result) = std::sync::mpsc::sync_channel(1);
    let reader = ExportReader {
        receiver,
        acknowledgement,
        pending: None,
        offset: 0,
    };
    let mut writer = ExportWriter { sender, result };
    let (fingerprint, contents) = std::thread::scope(|scope| {
        let export =
            scope.spawn(move || backend.export_nar(&request, metadata.nar_size, &mut writer));
        let parsed = if flat && metadata.content_address.is_none() {
            crate::store::nar::hash_regular_nar(reader, sink).map(|(nar, hash)| (nar, Some(hash)))
        } else {
            stage_nar(reader, sink).map(|nar| (nar, None))
        };
        let exported = export
            .join()
            .map_err(|_| io::Error::other("export backend thread panicked"))?;
        match parsed {
            Err(error) => Err(error),
            Ok(fingerprint) => {
                exported?;
                Ok(fingerprint)
            }
        }
    })?;
    if fingerprint.sha256 != metadata.nar_hash {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "exported NAR hash mismatch",
        ));
    }
    if fingerprint.size != metadata.nar_size {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "exported NAR size mismatch",
        ));
    }
    Ok((
        VerifiedStoreExport {
            metadata,
            nar_hash: fingerprint.sha256,
            nar_size: fingerprint.size,
        },
        contents,
    ))
}

struct ExportMessage {
    bytes: Vec<u8>,
}

struct ExportReader {
    acknowledgement: std::sync::mpsc::SyncSender<io::Result<()>>,
    receiver: std::sync::mpsc::Receiver<ExportMessage>,
    pending: Option<ExportMessage>,
    offset: usize,
}

impl Read for ExportReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        if self
            .pending
            .as_ref()
            .is_some_and(|message| self.offset == message.bytes.len())
        {
            self.pending
                .take()
                .ok_or_else(|| io::Error::other("export message missing"))?;
            self.acknowledgement
                .send(Ok(()))
                .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "export parser stopped"))?;
        }
        if self.pending.is_none() {
            self.pending = match self.receiver.recv() {
                Ok(message) => Some(message),
                Err(_) => return Ok(0),
            };
            self.offset = 0;
        }
        let message = self
            .pending
            .as_ref()
            .ok_or_else(|| io::Error::other("export message missing"))?;
        let remaining = &message.bytes[self.offset..];
        let read = remaining.len().min(buffer.len());
        buffer[..read].copy_from_slice(&remaining[..read]);
        self.offset += read;
        Ok(read)
    }
}

impl Drop for ExportReader {
    fn drop(&mut self) {
        if self.pending.take().is_some() {
            let _ = self.acknowledgement.send(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "export parser stopped",
            )));
        }
    }
}

struct ExportWriter {
    result: std::sync::mpsc::Receiver<io::Result<()>>,
    sender: std::sync::mpsc::SyncSender<ExportMessage>,
}

impl Write for ExportWriter {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.sender
            .send(ExportMessage {
                bytes: buffer.to_vec(),
            })
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "export parser stopped"))?;
        self.result
            .recv()
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "export parser stopped"))??;
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(serde::Deserialize)]
struct StorePathJson {
    signatures: Vec<String>,
    #[serde(rename = "narHash")]
    nar_hash: String,
    #[serde(rename = "narSize")]
    nar_size: u64,
    references: Vec<PathBuf>,
    deriver: Option<PathBuf>,
    ca: Option<String>,
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn configure_child_lifecycle(command: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;

    unsafe {
        command.pre_exec(|| {
            rustix::process::set_parent_process_death_signal(Some(rustix::process::Signal::KILL))
                .map_err(io::Error::from)?;
            if rustix::process::getppid() == Some(rustix::process::Pid::INIT) {
                return Err(io::Error::other("export owner exited before helper start"));
            }
            Ok(())
        });
    }
}

#[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
fn configure_child_lifecycle(_command: &mut std::process::Command) {}

pub(crate) fn parse_sha256_hex(value: &str) -> io::Result<[u8; 32]> {
    if value.len() != 64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid NAR hash",
        ));
    }
    let mut hash = [0_u8; 32];
    for (output, pair) in hash.iter_mut().zip(value.as_bytes().chunks_exact(2)) {
        *output = (hex_value(pair[0])? << 4) | hex_value(pair[1])?;
    }
    Ok(hash)
}

fn hex_value(value: u8) -> io::Result<u8> {
    match value {
        b'0'..=b'9' => Ok(value - b'0'),
        b'a'..=b'f' => Ok(value - b'a' + 10),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid NAR hash",
        )),
    }
}

fn parse_sha256_sri(value: &str) -> io::Result<[u8; 32]> {
    let encoded = value
        .strip_prefix("sha256-")
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "unsupported NAR hash"))?;
    base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid NAR hash"))?
        .try_into()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid NAR hash length"))
}

struct BoundedCommandOutput {
    status: std::process::ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    exceeded_limit: bool,
}

fn run_bounded_command(mut command: std::process::Command) -> io::Result<BoundedCommandOutput> {
    let mut child = command.spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("subprocess stdout not configured"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("subprocess stderr not configured"))?;
    let stdout_reader = std::thread::spawn(move || drain_bounded(stdout));
    let stderr_reader = std::thread::spawn(move || drain_bounded(stderr));
    let status = child.wait()?;
    let (stdout, stdout_exceeded) = stdout_reader
        .join()
        .map_err(|_| io::Error::other("subprocess stdout reader panicked"))??;
    let (stderr, stderr_exceeded) = stderr_reader
        .join()
        .map_err(|_| io::Error::other("subprocess stderr reader panicked"))??;
    Ok(BoundedCommandOutput {
        status,
        stdout,
        stderr,
        exceeded_limit: stdout_exceeded || stderr_exceeded,
    })
}

fn drain_bounded(mut source: impl Read) -> io::Result<(Vec<u8>, bool)> {
    let mut retained = Vec::new();
    let mut exceeded = false;
    let mut buffer = [0_u8; 8192];
    loop {
        let read = source.read(&mut buffer)?;
        if read == 0 {
            return Ok((retained, exceeded));
        }
        let available = MAXIMUM_SUBPROCESS_OUTPUT_BYTES.saturating_sub(retained.len());
        retained.extend_from_slice(&buffer[..read.min(available)]);
        exceeded |= read > available;
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod sync_tests;
