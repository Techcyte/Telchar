//! A pool belongs to one exact inventory entry and one routing generation.

use super::*;
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Clone)]
pub(crate) struct ConnectionPool {
    inner: Arc<Mutex<PoolState>>,
    maximum: usize,
}

#[derive(Default)]
struct PoolState {
    occupied: usize,
    idle: Vec<Connection>,
}

impl ConnectionPool {
    pub(crate) fn new(maximum: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(PoolState::default())),
            maximum,
        }
    }

    pub(super) fn acquire(
        &self,
        deadline: Instant,
        cancelled: &mut dyn FnMut() -> io::Result<bool>,
    ) -> io::Result<Lease> {
        loop {
            if cancelled()? {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "build requester disconnected",
                ));
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "build timed out"));
            }
            {
                let mut state = self.inner.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(connection) = state.idle.pop() {
                    return Ok(Lease {
                        pool: self.clone(),
                        connection: Some(connection),
                        recycled: false,
                    });
                }
                if state.occupied < self.maximum {
                    state.occupied += 1;
                    return Ok(Lease {
                        pool: self.clone(),
                        connection: None,
                        recycled: false,
                    });
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

pub(super) struct Lease {
    pool: ConnectionPool,
    pub(super) connection: Option<Connection>,
    recycled: bool,
}

impl Lease {
    pub(super) fn recycle(mut self) {
        if let Some(connection) = self.connection.take() {
            let mut state = self.pool.inner.lock().unwrap_or_else(|p| p.into_inner());
            state.idle.push(connection);
            // The idle connection still occupies its slot.
            self.recycled = true;
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if self.recycled {
            return;
        }
        // Close outside the pool lock: cleanup must not block unrelated leases.
        drop(self.connection.take());
        self.pool
            .inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .occupied -= 1;
    }
}

#[derive(Default)]
pub(super) struct ActiveConnection {
    stopped: bool,
    control: Option<Arc<ConnectionControl>>,
}

impl ActiveConnection {
    pub(super) fn stop(&mut self) {
        self.stopped = true;
        if let Some(control) = &self.control {
            control
                .child
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .kill_and_reap();
        }
    }

    pub(super) fn forward_diagnostic(
        &self,
        logs: &mut dyn FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        if let Some(control) = &self.control {
            if control.diagnostic.swap(false, Ordering::Relaxed) {
                logs(b"static SSH transport diagnostic\n")?;
            }
            if control.stderr_failed.load(Ordering::Relaxed) {
                return Err(io::Error::other("static SSH stderr reader failed"));
            }
        }
        Ok(())
    }
}

struct ConnectionControl {
    child: Mutex<ChildGuard>,
    diagnostic: AtomicBool,
    stderr_failed: AtomicBool,
}

pub(super) struct Connection {
    pub(super) remote: Option<WorkerClient<WorkerStream>>,
    control: Arc<ConnectionControl>,
    stderr_reader: Option<std::thread::JoinHandle<()>>,
    lifecycle: Option<std::thread::JoinHandle<()>>,
    keep_alive: Option<std::sync::mpsc::Sender<()>>,
    fingerprint: [u8; 32],
}

impl Connection {
    pub(super) fn substitute(&mut self, paths: &[Vec<u8>], timeout: Duration) -> io::Result<()> {
        let control = self.control.clone();
        crate::store::input_source::interrupt_at(
            Instant::now() + timeout,
            move || {
                control
                    .child
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .kill_and_reap();
            },
            || {
                let valid = self
                    .remote
                    .as_mut()
                    .expect("connected worker")
                    .query_valid_paths(paths, true)?;
                crate::store::input_source::validate_valid_paths(paths, &valid)
            },
        )
    }

    pub(super) fn prepare(
        lease: &mut Lease,
        config: &StaticSshBackendConfig,
        active: &Mutex<ActiveConnection>,
    ) -> io::Result<()> {
        let fingerprint = transport_fingerprint(config)?;
        if lease
            .connection
            .as_ref()
            .is_some_and(|c| c.fingerprint != fingerprint)
        {
            lease.connection = None;
        }
        if let Some(connection) = &mut lease.connection {
            connection.activate(active)?;
            // Only this read-only idle liveness probe may reconnect. Once the
            // transaction starts, any failure discards the connection, never retries it.
            if connection
                .remote
                .as_mut()
                .expect("connected worker")
                .query_valid_paths(&[], false)
                .is_ok()
            {
                return Ok(());
            }
            lease.connection = None;
        }
        let mut active = active.lock().unwrap_or_else(|p| p.into_inner());
        if active.stopped {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "static SSH connection stopped",
            ));
        }
        // Linux PDEATHSIG belongs to the spawning thread, not the process.
        // Keep that thread alive for the entire pooled connection lifetime.
        let mut command = ssh_command(config);
        let (child_sender, child_receiver) = std::sync::mpsc::sync_channel(1);
        let (keep_alive, lifetime) = std::sync::mpsc::channel();
        let lifecycle = std::thread::spawn(move || {
            let _ = child_sender.send(command.spawn().map(ChildGuard::new));
            let _ = lifetime.recv();
        });
        let mut child = child_receiver
            .recv()
            .map_err(|_| io::Error::other("static SSH process failed"))??;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("static SSH stdin is unavailable"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("static SSH stdout is unavailable"))?;
        let mut stderr = child
            .stderr
            .take()
            .ok_or_else(|| io::Error::other("static SSH stderr is unavailable"))?;
        let control = Arc::new(ConnectionControl {
            child: Mutex::new(child),
            diagnostic: AtomicBool::new(false),
            stderr_failed: AtomicBool::new(false),
        });
        active.control = Some(control.clone());
        drop(active);
        let reader_control = control.clone();
        let stderr_reader = std::thread::spawn(move || {
            let mut buffer = [0; MAXIMUM_BUILD_LOG_CHUNK_BYTES];
            loop {
                match stderr.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(_) => reader_control.diagnostic.store(true, Ordering::Relaxed),
                    Err(_) => {
                        reader_control.stderr_failed.store(true, Ordering::Relaxed);
                        break;
                    }
                }
            }
        });
        let mut connection = Self {
            remote: None,
            control,
            stderr_reader: Some(stderr_reader),
            lifecycle: Some(lifecycle),
            keep_alive: Some(keep_alive),
            fingerprint,
        };
        let connected_started = Instant::now();
        connection.remote = Some(
            WorkerClient::connect(WorkerStream { stdin, stdout })
                .map_err(|_| io::Error::other("static SSH worker protocol failed"))?,
        );
        tracing::trace!(
            event = "backend.static_ssh.protocol.connected",
            duration_ms = connected_started.elapsed().as_millis(),
            "static SSH worker protocol connected"
        );
        lease.connection = Some(connection);
        Ok(())
    }

    fn activate(&self, active: &Mutex<ActiveConnection>) -> io::Result<()> {
        let mut active = active.lock().unwrap_or_else(|p| p.into_inner());
        if active.stopped {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "static SSH connection stopped",
            ));
        }
        active.control = Some(self.control.clone());
        Ok(())
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.control
            .child
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .kill_and_reap();
        drop(self.remote.take());
        if let Some(reader) = self.stderr_reader.take() {
            let _ = reader.join();
        }
        drop(self.keep_alive.take());
        if let Some(lifecycle) = self.lifecycle.take() {
            let _ = lifecycle.join();
        }
    }
}

fn transport_fingerprint(config: &StaticSshBackendConfig) -> io::Result<[u8; 32]> {
    use std::os::unix::fs::MetadataExt;
    config.validate_transport_files()?;
    let mut digest = Sha256::new();
    for path in [config.identity_file(), config.known_hosts_file()] {
        let file = std::fs::File::open(path)
            .map_err(|_| io::Error::other("static SSH authentication file is unavailable"))?;
        let metadata = file.metadata()?;
        digest.update(metadata.mode().to_le_bytes());
        digest.update(metadata.uid().to_le_bytes());
        digest.update(metadata.len().to_le_bytes());
        let mut reader = file.take(1024 * 1024 + 1);
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes)?;
        if bytes.len() > 1024 * 1024 {
            return Err(io::Error::other(
                "static SSH authentication file exceeds limit",
            ));
        }
        digest.update(bytes);
    }
    Ok(digest.finalize().into())
}

#[cfg(test)]
#[path = "pool_tests.rs"]
mod tests;
