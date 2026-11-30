//! Bounded input-source operations shared by SSH and allocation workers.

use std::collections::BTreeSet;
use std::io;
use std::time::{Duration, Instant};

/// The interrupter must unblock the operation's I/O. The watchdog is always
/// joined; a timed-out protocol connection must never be reused.
pub fn interrupt_at<T>(
    deadline: Instant,
    interrupt: impl FnOnce() + Send,
    operation: impl FnOnce() -> io::Result<T>,
) -> io::Result<T> {
    std::thread::scope(|scope| {
        let (finished, waiting) = std::sync::mpsc::channel();
        let watchdog = scope.spawn(move || {
            if waiting
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .is_err()
            {
                interrupt();
            }
        });
        let result = operation();
        let expired = Instant::now() >= deadline;
        let _ = finished.send(());
        watchdog
            .join()
            .map_err(|_| io::Error::other("input substitution watchdog failed"))?;
        if expired {
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "input substitution timed out",
            ))
        } else {
            result
        }
    })
}

/// Accept only unique paths from the exact requested set, never daemon-supplied authority.
pub fn validate_valid_paths(paths: &[Vec<u8>], valid: &[Vec<u8>]) -> io::Result<()> {
    let allowed = paths.iter().collect::<BTreeSet<_>>();
    let actual = valid.iter().collect::<BTreeSet<_>>();
    if actual.len() != valid.len() || !actual.is_subset(&allowed) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "worker valid input set is not admitted",
        ));
    }
    Ok(())
}

/// Always discard the substitution connection. On error some paths may already
/// be installed; callers recheck validity on a fresh connection before fallback.
pub fn substitute_inputs(
    endpoint: &super::daemon::GatewayStoreEndpoint,
    paths: &[Vec<u8>],
    timeout: Duration,
) -> io::Result<()> {
    let deadline = Instant::now() + timeout;
    let stream = super::daemon::connect_until(endpoint, deadline)?;
    let shutdown = stream.try_clone()?;
    interrupt_at(
        deadline,
        move || {
            let _ = shutdown.shutdown(std::net::Shutdown::Both);
        },
        || {
            let mut client = nix_worker_protocol::WorkerClient::connect(stream)?;
            let valid = client.query_valid_paths(paths, true)?;
            validate_valid_paths(paths, &valid)
        },
    )
}

#[cfg(test)]
#[path = "input_source_tests.rs"]
mod tests;
