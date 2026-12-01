//! Serializes completion side effects within the single-active daemon.

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex, OnceLock, Weak};

use crate::persistence::{self, DatabaseSource, SharedBuild};

type CompletionLocks = HashMap<String, Weak<Mutex<()>>>;

// No database transaction spans validation or the external command. Database
// ownership fencing still decides whether a terminal write is authoritative.
// Key by derivation so claimed builds without an attempt and their successors
// cannot overlap finalization. Different derivations never share a guard.
pub(crate) fn finalization_lock(path: &str) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<CompletionLocks>> = OnceLock::new();
    let mut locks = LOCKS
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    locks.retain(|_, lock| lock.strong_count() > 0);
    let key = path.to_owned();
    if let Some(lock) = locks.get(&key).and_then(Weak::upgrade) {
        return lock;
    }
    let lock = Arc::new(Mutex::new(()));
    locks.insert(key, Arc::downgrade(&lock));
    lock
}

pub(crate) fn read_finalizing_attempt(
    database: &(impl DatabaseSource + ?Sized),
    path: &str,
    attempt_id: Option<i64>,
) -> io::Result<SharedBuild> {
    database
        .database()
        .map_err(io::Error::other)?
        .wait_for_ownership()?;
    let attempt =
        persistence::read_shared_build_attempt(database, path).map_err(io::Error::other)?;
    if attempt.as_ref().map(|attempt| attempt.attempt_id) != attempt_id {
        return Err(io::Error::other("finalizing attempt changed"));
    }
    persistence::read_shared_build(database, path)
        .map_err(io::Error::other)?
        .ok_or_else(|| io::Error::other("finalizing shared build unavailable"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::BackendKind;
    use crate::persistence::SharedBuildState;
    use std::time::Duration;

    #[test]
    fn finalization_rechecks_attempt_and_terminal_state_without_locking_other_derivations() {
        let fixture = telchar_test_support::postgres::PostgresFixture::start();
        persistence::migrate(fixture.url()).unwrap();
        let path = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-finalize.drv";
        let claim = || {
            persistence::claim_shared_build(
                fixture.url(),
                path,
                &[1; 32],
                "local",
                BackendKind::Local,
                BackendKind::Local.capabilities(),
                None,
                &["/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-finalize"],
            )
            .unwrap()
        };
        claim();
        let lock = finalization_lock(path);
        let guard = lock.lock().unwrap();
        assert!(finalization_lock("another-derivation").try_lock().is_ok());
        assert_eq!(
            read_finalizing_attempt(fixture.url(), path, None)
                .unwrap()
                .state,
            SharedBuildState::Claimed
        );
        persistence::start_shared_build(fixture.url(), path).unwrap();
        let attempt = persistence::read_shared_build_attempt(fixture.url(), path)
            .unwrap()
            .unwrap();
        assert!(read_finalizing_attempt(fixture.url(), path, None).is_err());
        assert!(
            read_finalizing_attempt(fixture.url(), path, Some(attempt.attempt_id + 1)).is_err()
        );
        persistence::complete_shared_build_failure(
            fixture.url(),
            path,
            "test-failure",
            &serde_json::json!({}),
            Duration::from_secs(60),
        )
        .unwrap();
        assert_eq!(
            read_finalizing_attempt(fixture.url(), path, Some(attempt.attempt_id))
                .unwrap()
                .state,
            SharedBuildState::Failed
        );
        drop(guard);
        let reused = finalization_lock(path);
        assert!(Arc::ptr_eq(&lock, &reused));
    }
}
