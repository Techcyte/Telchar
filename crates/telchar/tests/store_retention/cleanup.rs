//! Tests retry classification without weakening root identity checks.

use super::*;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tracing_subscriber::prelude::*;

struct ConcurrentRelease {
    root_directory: std::path::PathBuf,
    removals: Arc<AtomicUsize>,
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for ConcurrentRelease {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        if event.metadata().name() != "store.retention.release_validated" {
            return;
        }
        // Another releaser wins after the first releaser has validated the target.
        let roots = self.root_directory.clone();
        std::thread::spawn(move || {
            let mut backend = NixStoreRetentionBackend::new("unix:///missing", &roots).unwrap();
            backend
                .release(&[ReleasedRetentionEntry::new(
                    "released",
                    "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-output",
                )])
                .unwrap();
        })
        .join()
        .unwrap();
        self.removals.fetch_add(1, Ordering::SeqCst);
    }
}

fn concurrent_release_dispatch(roots: &std::path::Path) -> (tracing::Dispatch, Arc<AtomicUsize>) {
    // Keep multiple dispatchers registered so first-use callsite interest does not
    // depend on which parallel test thread reaches release first.
    static CALLSITE_REGISTRY: std::sync::OnceLock<tracing::Dispatch> = std::sync::OnceLock::new();
    CALLSITE_REGISTRY.get_or_init(|| tracing::Dispatch::new(tracing_subscriber::registry()));
    let removals = Arc::new(AtomicUsize::new(0));
    let subscriber = tracing_subscriber::registry().with(ConcurrentRelease {
        root_directory: roots.to_owned(),
        removals: removals.clone(),
    });
    (tracing::Dispatch::new(subscriber), removals)
}

#[test]
fn release_succeeds_when_matching_root_disappears_after_validation() {
    let roots = tempfile::tempdir().unwrap();
    fs::set_permissions(roots.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let path = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-output";
    std::os::unix::fs::symlink(path, roots.path().join("released")).unwrap();
    std::os::unix::fs::symlink(path, roots.path().join("unrelated")).unwrap();
    let mut backend = NixStoreRetentionBackend::new("unix:///missing", roots.path()).unwrap();
    let (dispatch, removals) = concurrent_release_dispatch(roots.path());

    let result = tracing::dispatcher::with_default(&dispatch, || {
        backend.release(&[ReleasedRetentionEntry::new("released", path)])
    });

    assert_eq!(
        removals.load(Ordering::SeqCst),
        1,
        "competing release must run after validation"
    );
    assert_eq!(
        fs::symlink_metadata(roots.path().join("released"))
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::NotFound
    );
    assert_eq!(
        fs::read_link(roots.path().join("unrelated")).unwrap(),
        std::path::Path::new(path)
    );
    result.expect("an already removed matching root is successfully released");
    backend
        .release(&[ReleasedRetentionEntry::new("released", path)])
        .unwrap();
}

#[test]
fn maintenance_continues_when_matching_root_disappears_after_validation() {
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).unwrap();
    fixture.connect().batch_execute("INSERT INTO build_requests (request_id,derivation_path,system) VALUES ('cleanup-request','/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-cleanup.drv','x86_64-linux'); INSERT INTO store_leases (lease_id,owner_kind,owner_id,store_path,purpose,state,nar_size,created_at,released_at) VALUES ('released','request','cleanup-request','/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-output','input','released',1,now(),now()), ('unrelated','request','cleanup-request','/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-output','input','active',1,now(),NULL)").unwrap();
    let owner = Arc::new(
        telchar::service::singleton_ownership::SingletonOwnership::acquire(
            fixture.url(),
            Duration::from_secs(20),
        )
        .unwrap(),
    );
    let roots = tempfile::tempdir().unwrap();
    fs::set_permissions(roots.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let path = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-output";
    for lease in ["released", "unrelated"] {
        std::os::unix::fs::symlink(path, roots.path().join(lease)).unwrap();
    }
    let mut backend = NixStoreRetentionBackend::new("unix:///missing", roots.path()).unwrap();
    let (dispatch, removals) = concurrent_release_dispatch(roots.path());
    let database = owner.database().clone();
    let passes = Arc::new(AtomicUsize::new(0));
    let observed_passes = passes.clone();
    let mut service = telchar::service::daemon_services::MaintenanceService::start_with_ownership(
        Duration::from_millis(20),
        owner.clone(),
        move || {
            tracing::dispatcher::with_default(&dispatch, || {
                telchar::store::retention::reconcile_released_request_leases(
                    &database,
                    &mut backend,
                )
            })?;
            observed_passes.fetch_add(1, Ordering::SeqCst);
            Ok(())
        },
    )
    .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while passes.load(Ordering::SeqCst) < 2 {
        service
            .check()
            .expect("idempotent root cleanup must not terminate maintenance");
        assert!(
            std::time::Instant::now() < deadline,
            "maintenance must keep running"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    service.shutdown().unwrap();
    assert_eq!(removals.load(Ordering::SeqCst), 1);
    assert_eq!(
        telchar::persistence::read_store_lease(fixture.url(), "released")
            .unwrap()
            .unwrap()
            .state,
        telchar::persistence::StoreLeaseState::Reconciled
    );
    assert_eq!(
        telchar::persistence::read_store_lease(fixture.url(), "unrelated")
            .unwrap()
            .unwrap()
            .state,
        telchar::persistence::StoreLeaseState::Active
    );
    assert_eq!(
        fs::read_link(roots.path().join("unrelated")).unwrap(),
        std::path::Path::new(path)
    );
    assert!(owner.verify_available().unwrap());
}

#[test]
fn release_rejects_non_symlink_without_removal() {
    let roots = tempfile::tempdir().unwrap();
    fs::set_permissions(roots.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let root = roots.path().join("released");
    let mut backend = NixStoreRetentionBackend::new("unix:///missing", roots.path()).unwrap();
    for directory in [false, true] {
        if directory {
            fs::create_dir(&root).unwrap();
        } else {
            fs::write(&root, "not a root").unwrap();
        }
        let error = backend
            .release(&[ReleasedRetentionEntry::new(
                "released",
                "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-output",
            )])
            .unwrap_err();
        assert!(!telchar::store::retention::cleanup_retryable(&error));
        assert!(
            !fs::symlink_metadata(&root)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        if directory {
            fs::remove_dir(&root).unwrap();
        } else {
            fs::remove_file(&root).unwrap();
        }
    }
}

#[test]
fn cleanup_permission_failure_preserves_root_for_retry() {
    let root = tempfile::tempdir().unwrap();
    let roots = root.path().join("roots");
    fs::create_dir(&roots).unwrap();
    fs::set_permissions(&roots, fs::Permissions::from_mode(0o700)).unwrap();
    let path = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-output";
    std::os::unix::fs::symlink(path, roots.join("released")).unwrap();
    let mut backend = NixStoreRetentionBackend::new("unix:///missing", &roots).unwrap();
    fs::set_permissions(&roots, fs::Permissions::from_mode(0o500)).unwrap();
    let result = backend.release(&[ReleasedRetentionEntry::new("released", path)]);
    let preparation = NixStoreRetentionBackend::new("unix:///missing", &roots);
    fs::set_permissions(&roots, fs::Permissions::from_mode(0o700)).unwrap();
    let error = result.expect_err("read-only directory prevents root removal");
    assert!(telchar::store::retention::cleanup_retryable(&error));
    assert!(telchar::store::retention::cleanup_retryable(
        &preparation
            .err()
            .expect("read-only root directory rejects backend preparation")
    ));
    assert_eq!(
        fs::read_link(roots.join("released")).unwrap(),
        std::path::Path::new(path)
    );
    backend
        .release(&[ReleasedRetentionEntry::new("released", path)])
        .unwrap();
    assert!(!roots.join("released").exists());
    std::os::unix::fs::symlink(
        "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-foreign",
        roots.join("released"),
    )
    .unwrap();
    let error = backend
        .release(&[ReleasedRetentionEntry::new("released", path)])
        .unwrap_err();
    assert!(!telchar::store::retention::cleanup_retryable(&error));
}

#[test]
fn maintenance_retries_root_cleanup_without_losing_reconciliation() {
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).unwrap();
    fixture.connect().batch_execute("INSERT INTO build_requests (request_id,derivation_path,system) VALUES ('cleanup-request','/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-cleanup.drv','x86_64-linux'); INSERT INTO store_leases (lease_id,owner_kind,owner_id,store_path,purpose,state,nar_size,created_at,released_at) VALUES ('released','request','cleanup-request','/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-output','input','released',1,now(),now())").unwrap();
    let owner = std::sync::Arc::new(
        telchar::service::singleton_ownership::SingletonOwnership::acquire(
            fixture.url(),
            Duration::from_secs(20),
        )
        .unwrap(),
    );
    let root = tempfile::tempdir().unwrap();
    let roots = root.path().join("roots");
    fs::create_dir(&roots).unwrap();
    fs::set_permissions(&roots, fs::Permissions::from_mode(0o700)).unwrap();
    std::os::unix::fs::symlink(
        "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-output",
        roots.join("released"),
    )
    .unwrap();
    let mut backend = NixStoreRetentionBackend::new("unix:///missing", &roots).unwrap();
    fs::set_permissions(&roots, fs::Permissions::from_mode(0o500)).unwrap();
    let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed = attempts.clone();
    let database = owner.database().clone();
    let mut service = telchar::service::daemon_services::MaintenanceService::start_with_ownership(
        Duration::from_millis(20),
        owner,
        move || {
            observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            telchar::store::retention::reconcile_released_request_leases(&database, &mut backend)
        },
    )
    .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while attempts.load(std::sync::atomic::Ordering::SeqCst) < 2 {
        service.check().unwrap();
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        telchar::persistence::read_store_lease(fixture.url(), "released")
            .unwrap()
            .unwrap()
            .state,
        telchar::persistence::StoreLeaseState::Released
    );
    assert!(fs::symlink_metadata(roots.join("released")).is_ok());
    fs::set_permissions(&roots, fs::Permissions::from_mode(0o700)).unwrap();
    loop {
        service.check().unwrap();
        if telchar::persistence::read_store_lease(fixture.url(), "released")
            .unwrap()
            .unwrap()
            .state
            == telchar::persistence::StoreLeaseState::Reconciled
        {
            break;
        }
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    service.shutdown().unwrap();
    assert!(fs::symlink_metadata(roots.join("released")).is_err());
}
