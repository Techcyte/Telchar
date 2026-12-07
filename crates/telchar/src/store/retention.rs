//! Maintains durable GC roots and reconciles released or expired retained outputs.

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const OPERATION_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const ABANDONED_LEASE_PAGE_SIZE: usize = nix_worker_protocol::MAXIMUM_BUILD_DERIVATION_INPUT_SOURCES
    + nix_worker_protocol::MAXIMUM_BUILD_DERIVATION_OUTPUTS
    + 1;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RetentionEntry {
    lease_id: String,
    store_path: String,
}

impl RetentionEntry {
    pub fn new(lease_id: impl Into<String>, store_path: impl Into<String>) -> Self {
        Self {
            lease_id: lease_id.into(),
            store_path: store_path.into(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RetainedPath {
    lease_id: String,
    store_path: String,
    root_path: PathBuf,
    created: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReleasedRetentionEntry {
    lease_id: String,
    store_path: String,
}

impl ReleasedRetentionEntry {
    pub fn new(lease_id: impl Into<String>, store_path: impl Into<String>) -> Self {
        Self {
            lease_id: lease_id.into(),
            store_path: store_path.into(),
        }
    }
}

pub trait StoreRetentionBackend: Send {
    fn hook_delivery_lock(&self) -> io::Result<fs::File>;
    fn retain(&mut self, entries: &[RetentionEntry]) -> io::Result<Vec<RetainedPath>>;
    fn rollback(&mut self, retained: &[RetainedPath]) -> io::Result<()>;
    fn release(&mut self, released: &[ReleasedRetentionEntry]) -> io::Result<()>;
}

#[derive(Debug)]
struct CleanupFailure(io::Error);

impl std::fmt::Display for CleanupFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("store root cleanup pending")
    }
}

impl std::error::Error for CleanupFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

pub fn cleanup_retryable(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|source| source.is::<CleanupFailure>())
}

fn cleanup_error(error: io::Error) -> io::Error {
    if matches!(
        error.kind(),
        io::ErrorKind::PermissionDenied
            | io::ErrorKind::WouldBlock
            | io::ErrorKind::Interrupted
            | io::ErrorKind::TimedOut
    ) {
        io::Error::other(CleanupFailure(error))
    } else {
        retention_error()
    }
}

pub fn reconcile_released_request_leases(
    database: &(impl crate::persistence::DatabaseSource + ?Sized),
    backend: &mut dyn StoreRetentionBackend,
) -> io::Result<()> {
    while reconcile_released_request_lease_page(database, backend)? == 256 {}
    Ok(())
}

fn reconcile_released_request_lease_page(
    database: &(impl crate::persistence::DatabaseSource + ?Sized),
    backend: &mut dyn StoreRetentionBackend,
) -> io::Result<usize> {
    let leases = crate::persistence::read_released_request_leases_page(database, None, 256)
        .map_err(|_| retention_error())?;
    reconcile_lease_roots(database, backend, &leases)?;
    Ok(leases.len())
}

fn reconcile_lease_roots(
    database: &(impl crate::persistence::DatabaseSource + ?Sized),
    backend: &mut dyn StoreRetentionBackend,
    leases: &[crate::persistence::StoreLeaseRecord],
) -> io::Result<()> {
    let entries = leases
        .iter()
        .map(|lease| ReleasedRetentionEntry::new(&lease.lease_id, &lease.store_path))
        .collect::<Vec<_>>();
    backend.release(&entries)?;
    let lease_ids = leases
        .iter()
        .map(|lease| lease.lease_id.clone())
        .collect::<Vec<_>>();
    crate::persistence::reconcile_store_leases(database, &lease_ids).map_err(|_| retention_error())
}

pub fn reconcile_startup_retention(
    database: &(impl crate::persistence::DatabaseSource + ?Sized),
    backend: &mut dyn StoreRetentionBackend,
    now: SystemTime,
) -> io::Result<()> {
    crate::persistence::close_open_protocol_sessions(database).map_err(|_| retention_error())?;
    reconcile_output_retention_inner(database, backend, now, true)
}

fn reconcile_abandoned_request_leases(
    database: &(impl crate::persistence::DatabaseSource + ?Sized),
    backend: &mut dyn StoreRetentionBackend,
    drain: bool,
) -> io::Result<()> {
    loop {
        let batch = crate::persistence::release_abandoned_request_leases_batch(
            database,
            ABANDONED_LEASE_PAGE_SIZE,
        )
        .map_err(|_| retention_error())?;
        reconcile_lease_roots(database, backend, &batch.leases)?;
        if !drain || batch.progressed_requests == 0 {
            return Ok(());
        }
    }
}

/// Reconciles one candidate batch and one page of each pending lease class.
/// Startup and explicit released-root cleanup retain their drain semantics.
pub fn reconcile_output_retention(
    database: &(impl crate::persistence::DatabaseSource + ?Sized),
    backend: &mut dyn StoreRetentionBackend,
    now: SystemTime,
) -> io::Result<()> {
    reconcile_output_retention_inner(database, backend, now, false)
}

fn reconcile_output_retention_inner(
    database: &(impl crate::persistence::DatabaseSource + ?Sized),
    backend: &mut dyn StoreRetentionBackend,
    now: SystemTime,
    drain: bool,
) -> io::Result<()> {
    let result = (|| {
        reconcile_abandoned_request_leases(database, backend, drain)?;
        if drain {
            reconcile_released_request_leases(database, backend)?;
        } else {
            reconcile_released_request_lease_page(database, backend)?;
        }
        let mut after_lease_id = None;
        loop {
            let released = crate::persistence::release_expired_request_output_leases(
                database,
                now,
                after_lease_id.as_deref(),
                256,
            )
            .map_err(|_| retention_error())?;
            if released.is_empty() {
                return Ok(());
            }
            reconcile_lease_roots(database, backend, &released)?;
            after_lease_id = released.last().map(|lease| lease.lease_id.clone());
            if !drain || released.len() < 256 {
                return Ok(());
            }
        }
    })();
    match &result {
        Ok(()) => tracing::info!(
            event = "gateway.output_retention.reconciled",
            operation = "expire-output-retention",
            result = "succeeded",
        ),
        Err(_) => tracing::warn!(
            event = "gateway.output_retention.reconciled",
            operation = "expire-output-retention",
            result = "failed",
        ),
    }
    result
}

pub(crate) fn unavailable_backend() -> Box<dyn StoreRetentionBackend> {
    Box::new(UnavailableStoreRetentionBackend)
}

#[cfg(debug_assertions)]
pub(crate) fn filesystem_backend(
    root_directory: impl Into<PathBuf>,
) -> io::Result<Box<dyn StoreRetentionBackend>> {
    Ok(Box::new(FilesystemStoreRetentionBackend::new(
        root_directory,
    )?))
}

pub(crate) fn backend_for_gateway_store(
    store_uri: impl Into<String>,
    root_directory: impl Into<PathBuf>,
) -> io::Result<Box<dyn StoreRetentionBackend>> {
    Ok(Box::new(NixStoreRetentionBackend::new(
        store_uri,
        root_directory,
    )?))
}

pub fn backend_from_environment() -> io::Result<Box<dyn StoreRetentionBackend>> {
    let store_uri = std::env::var("TELCHAR_GATEWAY_STORE_URI").ok();
    let root_directory = std::env::var_os("TELCHAR_GATEWAY_GC_ROOT_DIRECTORY");
    match (store_uri, root_directory) {
        #[cfg(debug_assertions)]
        (Some(_), Some(root_directory))
            if std::env::var_os("TELCHAR_TEST_STORE_RETENTION").is_some() =>
        {
            filesystem_backend(root_directory)
        }
        (Some(store_uri), Some(root_directory)) => {
            backend_for_gateway_store(store_uri, root_directory)
        }
        _ => Ok(unavailable_backend()),
    }
}

#[cfg(debug_assertions)]
struct FilesystemStoreRetentionBackend {
    root_directory: PathBuf,
}

#[cfg(debug_assertions)]
impl FilesystemStoreRetentionBackend {
    fn new(root_directory: impl Into<PathBuf>) -> io::Result<Self> {
        Ok(Self {
            root_directory: validate_root_directory(root_directory.into())?,
        })
    }
}

#[cfg(debug_assertions)]
impl StoreRetentionBackend for FilesystemStoreRetentionBackend {
    fn hook_delivery_lock(&self) -> io::Result<fs::File> {
        hook_delivery_lock(&self.root_directory)
    }

    fn retain(&mut self, entries: &[RetentionEntry]) -> io::Result<Vec<RetainedPath>> {
        validate_entries(entries, &self.root_directory)?;
        let mut retained = Vec::with_capacity(entries.len());
        for entry in entries {
            let root_path = self.root_directory.join(&entry.lease_id);
            let created = create_root(&root_path, &entry.store_path)?;
            retained.push(RetainedPath {
                lease_id: entry.lease_id.clone(),
                store_path: entry.store_path.clone(),
                root_path,
                created,
            });
        }
        Ok(retained)
    }

    fn rollback(&mut self, retained: &[RetainedPath]) -> io::Result<()> {
        let result = rollback_paths(&self.root_directory, retained);
        tracing::debug!(event = "store.retention.completed", operation = "rollback", path_count = retained.len(), success = result.is_ok(), error_kind = ?result.as_ref().err().map(io::Error::kind));
        result
    }

    fn release(&mut self, released: &[ReleasedRetentionEntry]) -> io::Result<()> {
        let result = release_paths(&self.root_directory, released);
        tracing::debug!(event = "store.retention.completed", operation = "release", path_count = released.len(), success = result.is_ok(), error_kind = ?result.as_ref().err().map(io::Error::kind));
        result
    }
}

struct UnavailableStoreRetentionBackend;

impl StoreRetentionBackend for UnavailableStoreRetentionBackend {
    fn hook_delivery_lock(&self) -> io::Result<fs::File> {
        Err(retention_error())
    }

    fn retain(&mut self, entries: &[RetentionEntry]) -> io::Result<Vec<RetainedPath>> {
        if entries.is_empty() {
            Ok(Vec::new())
        } else {
            Err(retention_error())
        }
    }

    fn rollback(&mut self, retained: &[RetainedPath]) -> io::Result<()> {
        if retained.is_empty() {
            Ok(())
        } else {
            Err(retention_error())
        }
    }

    fn release(&mut self, released: &[ReleasedRetentionEntry]) -> io::Result<()> {
        if released.is_empty() {
            Ok(())
        } else {
            Err(retention_error())
        }
    }
}

pub struct NixStoreRetentionBackend {
    socket_path: PathBuf,
    store_directory: Vec<u8>,
    root_directory: PathBuf,
}

impl NixStoreRetentionBackend {
    pub fn new(
        store_uri: impl Into<String>,
        root_directory: impl Into<PathBuf>,
    ) -> io::Result<Self> {
        Self::new_with_store_directory(store_uri, "/nix/store", root_directory)
    }

    pub fn new_with_store_directory(
        store_uri: impl Into<String>,
        store_directory: impl AsRef<Path>,
        root_directory: impl Into<PathBuf>,
    ) -> io::Result<Self> {
        let store_uri = store_uri.into();
        let socket_path = store_uri
            .strip_prefix("unix://")
            .filter(|path| path.starts_with('/') && !path.as_bytes().contains(&0))
            .map(PathBuf::from)
            .ok_or_else(retention_error)?;
        let store_directory = store_directory
            .as_ref()
            .as_os_str()
            .as_encoded_bytes()
            .to_vec();
        let root_directory = validate_root_directory(root_directory.into())?;
        Ok(Self {
            socket_path,
            store_directory,
            root_directory,
        })
    }

    #[doc(hidden)]
    pub fn operation_timeout(&self) -> Duration {
        OPERATION_TIMEOUT
    }

    fn retain_entries(&mut self, entries: &[RetentionEntry]) -> io::Result<Vec<RetainedPath>> {
        validate_entries(entries, &self.root_directory)?;
        let stream = UnixStream::connect(&self.socket_path).map_err(|error| {
            log_retention_failure("connect", &error);
            retention_error()
        })?;
        stream
            .set_read_timeout(Some(OPERATION_TIMEOUT))
            .map_err(|error| {
                log_retention_failure("read-timeout", &error);
                retention_error()
            })?;
        stream
            .set_write_timeout(Some(OPERATION_TIMEOUT))
            .map_err(|error| {
                log_retention_failure("write-timeout", &error);
                retention_error()
            })?;
        let mut client = nix_worker_protocol::WorkerClient::connect_with_store_directory(
            stream,
            &self.store_directory,
        )
        .map_err(|error| {
            log_retention_failure("handshake", &error);
            retention_error()
        })?;
        let mut retained = Vec::with_capacity(entries.len());
        for entry in entries {
            client
                .add_temporary_root(entry.store_path.as_bytes())
                .map_err(|error| {
                    tracing::error!(
                        event = "gateway.store_retention.failed",
                        operation = "add-temporary-root",
                        diagnostic = %error,
                        "gateway store retention failed"
                    );
                    let _ = self.rollback(&retained);
                    retention_error()
                })?;
            let root_path = self.root_directory.join(&entry.lease_id);
            let created = match create_root(&root_path, &entry.store_path) {
                Ok(created) => created,
                Err(error) => {
                    log_retention_failure("create-root", &error);
                    let _ = self.rollback(&retained);
                    return Err(retention_error());
                }
            };
            let retained_path = RetainedPath {
                lease_id: entry.lease_id.clone(),
                store_path: entry.store_path.clone(),
                root_path,
                created,
            };
            retained.push(retained_path);
            if let Err(error) = client.add_indirect_root(
                retained
                    .last()
                    .expect("retained path exists")
                    .root_path
                    .as_os_str()
                    .as_encoded_bytes(),
            ) {
                tracing::error!(
                    event = "gateway.store_retention.failed",
                    operation = "add-indirect-root",
                    diagnostic = %error,
                    "gateway store retention failed"
                );
                let _ = self.rollback(&retained);
                return Err(retention_error());
            }
        }
        Ok(retained)
    }
}

impl StoreRetentionBackend for NixStoreRetentionBackend {
    fn hook_delivery_lock(&self) -> io::Result<fs::File> {
        hook_delivery_lock(&self.root_directory)
    }

    fn retain(&mut self, entries: &[RetentionEntry]) -> io::Result<Vec<RetainedPath>> {
        if entries.is_empty() {
            return Ok(Vec::new());
        }
        let started = std::time::Instant::now();
        tracing::debug!(
            event = "store.retention.started",
            operation = "retain",
            path_count = entries.len()
        );
        let result = self.retain_entries(entries);
        tracing::debug!(event = "store.retention.completed", operation = "retain", path_count = entries.len(), success = result.is_ok(), error_kind = ?result.as_ref().err().map(io::Error::kind), elapsed_ms = started.elapsed().as_millis());
        result
    }

    fn rollback(&mut self, retained: &[RetainedPath]) -> io::Result<()> {
        let result = rollback_paths(&self.root_directory, retained);
        tracing::debug!(event = "store.retention.completed", operation = "rollback", path_count = retained.len(), success = result.is_ok(), error_kind = ?result.as_ref().err().map(io::Error::kind));
        result
    }

    fn release(&mut self, released: &[ReleasedRetentionEntry]) -> io::Result<()> {
        let result = release_paths(&self.root_directory, released);
        tracing::debug!(event = "store.retention.completed", operation = "release", path_count = released.len(), success = result.is_ok(), error_kind = ?result.as_ref().err().map(io::Error::kind));
        result
    }
}

fn rollback_paths(root_directory: &Path, retained: &[RetainedPath]) -> io::Result<()> {
    for path in retained.iter().filter(|path| path.created).rev() {
        if path.root_path.parent() != Some(root_directory) {
            let error = retention_error();
            log_retention_failure("rollback-parent", &error);
            return Err(error);
        }
        let linked = fs::read_link(&path.root_path).map_err(|error| {
            log_retention_failure("rollback-read-root", &error);
            retention_error()
        })?;
        if linked != Path::new(&path.store_path) {
            let error = retention_error();
            log_retention_failure("rollback-conflict", &error);
            return Err(error);
        }
        fs::remove_file(&path.root_path).map_err(|error| {
            log_retention_failure("rollback-remove-root", &error);
            retention_error()
        })?;
    }
    Ok(())
}

fn release_paths(root_directory: &Path, released: &[ReleasedRetentionEntry]) -> io::Result<()> {
    if released.is_empty() {
        return Ok(());
    }
    let mut released = released.to_vec();
    validate_released_entries(&released, root_directory).inspect_err(|error| {
        log_retention_failure("release-validation", error);
    })?;
    released.sort_by(|left, right| left.lease_id.cmp(&right.lease_id));
    for entry in released {
        let root_path = root_directory.join(&entry.lease_id);
        match fs::symlink_metadata(&root_path) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                let linked = fs::read_link(&root_path).map_err(|error| {
                    log_retention_failure("release-read-root", &error);
                    cleanup_error(error)
                })?;
                if linked != Path::new(&entry.store_path) {
                    let error = retention_error();
                    log_retention_failure("release-conflict", &error);
                    return Err(error);
                }
                tracing::debug!(name: "store.retention.release_validated", operation = "release");
                match fs::remove_file(&root_path) {
                    Ok(()) => {}
                    // A concurrent releaser may have removed this validated root.
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => {
                        log_retention_failure("release-remove-root", &error);
                        return Err(cleanup_error(error));
                    }
                }
            }
            Ok(_) => {
                let error = retention_error();
                log_retention_failure("release-conflict", &error);
                return Err(error);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                log_retention_failure("release-read-root", &error);
                return Err(cleanup_error(error));
            }
        }
    }
    Ok(())
}

fn hook_delivery_lock(directory: &Path) -> io::Result<fs::File> {
    let lock = fs::OpenOptions::new().read(true).open(directory)?;
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        match rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => return Ok(lock),
            Err(rustix::io::Errno::WOULDBLOCK) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => return Err(io::Error::from(error)),
        }
    }
}

fn create_root(root_path: &Path, store_path: &str) -> io::Result<bool> {
    match fs::symlink_metadata(root_path) {
        Ok(metadata) => {
            if !metadata.file_type().is_symlink()
                || fs::read_link(root_path)? != Path::new(store_path)
            {
                return Err(retention_error());
            }
            return Ok(false);
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return Err(retention_error()),
    }
    std::os::unix::fs::symlink(store_path, root_path).map_err(|_| retention_error())?;
    Ok(true)
}

fn validate_root_directory(directory: PathBuf) -> io::Result<PathBuf> {
    if !directory.is_absolute() || directory.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(retention_error());
    }
    let directory = fs::canonicalize(directory).map_err(|_| retention_error())?;
    if directory.starts_with("/nix/store") {
        return Err(retention_error());
    }
    let metadata = fs::metadata(&directory).map_err(|_| retention_error())?;
    if !metadata.is_dir() || metadata.permissions().mode() & 0o022 != 0 {
        return Err(retention_error());
    }
    static PROBE_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let probe = directory.join(format!(
        ".telchar-retention-probe-{}-{}",
        std::process::id(),
        PROBE_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
        .map_err(cleanup_error)?;
    drop(file);
    fs::remove_file(probe).map_err(cleanup_error)?;
    Ok(directory)
}

fn validate_entries(entries: &[RetentionEntry], root_directory: &Path) -> io::Result<()> {
    if entries.len() > nix_worker_protocol::MAXIMUM_BUILD_DERIVATION_INPUT_SOURCES + 1 {
        return Err(retention_error());
    }
    for entry in entries {
        if entry.lease_id.is_empty()
            || entry.lease_id.len() > crate::service::ipc::MAX_IPC_COMPONENT_BYTES
            || entry
                .lease_id
                .bytes()
                .any(|byte| matches!(byte, b'/' | b'\0' | b'\n' | b'\r'))
            || !valid_store_path(&entry.store_path)
            || root_directory.join(&entry.lease_id).parent() != Some(root_directory)
        {
            return Err(retention_error());
        }
    }
    Ok(())
}

fn validate_released_entries(
    released: &[ReleasedRetentionEntry],
    root_directory: &Path,
) -> io::Result<()> {
    if released.len()
        > nix_worker_protocol::MAXIMUM_BUILD_DERIVATION_INPUT_SOURCES
            + nix_worker_protocol::MAXIMUM_BUILD_DERIVATION_OUTPUTS
            + 1
    {
        return Err(retention_error());
    }
    let mut lease_ids = std::collections::HashSet::new();
    for entry in released {
        if entry.lease_id.is_empty()
            || entry.lease_id.len() > crate::service::ipc::MAX_IPC_COMPONENT_BYTES
            || entry
                .lease_id
                .bytes()
                .any(|byte| matches!(byte, b'/' | b'\0' | b'\n' | b'\r'))
            || !valid_store_path(&entry.store_path)
            || root_directory.join(&entry.lease_id).parent() != Some(root_directory)
            || !lease_ids.insert(&entry.lease_id)
        {
            return Err(retention_error());
        }
    }
    Ok(())
}

fn valid_store_path(path: &str) -> bool {
    const HASH_ALPHABET: &[u8] = b"0123456789abcdfghijklmnpqrsvwxyz";
    let Some(name) = path.rsplit('/').next() else {
        return false;
    };
    let bytes = name.as_bytes();
    path.len() <= nix_worker_protocol::MAXIMUM_WORKER_STORE_PATH_BYTES
        && bytes.len() > 33
        && bytes[32] == b'-'
        && bytes[..32].iter().all(|byte| HASH_ALPHABET.contains(byte))
        && bytes[33..].iter().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.' | b'_' | b'?' | b'=')
        })
}

fn log_retention_failure(operation: &'static str, error: &io::Error) {
    tracing::error!(
        event = "gateway.store_retention.failed",
        operation,
        diagnostic = %error,
        "gateway store retention failed"
    );
}

fn retention_error() -> io::Error {
    io::Error::other("gateway store retention failed")
}
