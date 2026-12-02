//! Bounded maintenance work against a disposable PostgreSQL backlog.

use super::*;

fn seed_abandoned_requests(fixture: &PostgresFixture, count: i32, with_leases: bool) {
    let mut client = fixture.connect();
    client.batch_execute("INSERT INTO protocol_sessions (session_id,requester_reference,state,closed_at) VALUES ('backlog-session','fixture','closed',now())").unwrap();
    client.execute("INSERT INTO build_requests (request_id,derivation_path,system) SELECT 'request-' || lpad(n::text,4,'0'), '/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-backlog.drv', 'x86_64-linux' FROM generate_series(0,$1 - 1) n", &[&count]).unwrap();
    client.batch_execute("INSERT INTO request_attachments (session_id,request_id,state) SELECT 'backlog-session',request_id,'attached' FROM build_requests").unwrap();
    if with_leases {
        client.batch_execute("INSERT INTO store_leases (lease_id,owner_kind,owner_id,store_path,purpose,state,nar_size) SELECT replace(request_id,'request-','lease-'),'request',request_id,derivation_path,'derivation','active',1 FROM build_requests").unwrap();
    }
}

#[test]
fn abandoned_discovery_locks_only_a_bounded_candidate_page() {
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).unwrap();
    seed_abandoned_requests(&fixture, 300, true);
    let mut blocker = fixture.connect();
    let mut transaction = blocker.transaction().unwrap();
    transaction
        .query_one(
            "SELECT lease_id FROM store_leases WHERE lease_id = 'lease-0000' FOR UPDATE",
            &[],
        )
        .unwrap();
    let url = format!(
        "{}&application_name=bounded-abandoned-discovery",
        fixture.url()
    );
    let worker = std::thread::spawn(move || {
        telchar::persistence::release_abandoned_request_leases(&url, 16)
    });
    let mut observer = fixture.connect();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let waiting = loop {
        let waiting: bool = observer.query_one("SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE application_name = 'bounded-abandoned-discovery' AND wait_event_type = 'Lock')", &[]).unwrap().get(0);
        if waiting || std::time::Instant::now() >= deadline {
            break waiting;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let unlocked = observer
        .query(
            "SELECT request_id FROM request_attachments FOR UPDATE SKIP LOCKED",
            &[],
        )
        .unwrap()
        .len();
    transaction.rollback().unwrap();
    let released = worker.join().unwrap().unwrap();
    assert!(
        waiting,
        "release must be paused behind the first lease lock"
    );
    assert_eq!(unlocked, 284, "discovery must not lock the entire backlog");
    assert_eq!(released.len(), 1);
}

#[test]
fn abandoned_discovery_bounds_zero_lease_attachment_progress() {
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).unwrap();
    seed_abandoned_requests(&fixture, 300, false);
    let released =
        telchar::persistence::release_abandoned_request_leases(fixture.url(), 16).unwrap();
    assert!(released.is_empty());
    let detached: i64 = fixture
        .connect()
        .query_one(
            "SELECT count(*) FROM request_attachments WHERE state = 'detached'",
            &[],
        )
        .unwrap()
        .get(0);
    assert_eq!(
        detached, 16,
        "zero-lease requests still consume candidate budget"
    );
}

fn root_backend() -> (tempfile::TempDir, NixStoreRetentionBackend) {
    let roots = tempfile::tempdir().unwrap();
    fs::set_permissions(roots.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let backend = NixStoreRetentionBackend::new("unix:///missing", roots.path()).unwrap();
    (roots, backend)
}

#[test]
fn maintenance_bounds_released_and_expired_pages_but_eventually_drains_both() {
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).unwrap();
    let mut client = fixture.connect();
    client.batch_execute("INSERT INTO build_requests (request_id,derivation_path,system) VALUES ('backlog','/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-backlog.drv','x86_64-linux');
        INSERT INTO store_leases (lease_id,owner_kind,owner_id,store_path,purpose,state,created_at,released_at,expires_at)
        SELECT 'released-' || n,'request','backlog','/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-output','output','released',now() - interval '2 hours',now(),now() - interval '1 hour' FROM generate_series(1,300) n;
        INSERT INTO store_leases (lease_id,owner_kind,owner_id,store_path,purpose,state,created_at,expires_at)
        SELECT 'expired-' || n,'request','backlog','/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-output','output','active',now() - interval '2 hours',now() - interval '1 hour' FROM generate_series(1,300) n;").unwrap();
    let (_roots, mut backend) = root_backend();
    telchar::store::retention::reconcile_output_retention(
        fixture.url(),
        &mut backend,
        SystemTime::now(),
    )
    .unwrap();
    let counts = client.query_one("SELECT count(*) FILTER (WHERE state = 'released'),count(*) FILTER (WHERE state = 'active'),count(*) FILTER (WHERE state = 'reconciled') FROM store_leases", &[]).unwrap();
    assert_eq!(counts.get::<_, i64>(0), 44);
    assert_eq!(counts.get::<_, i64>(1), 44);
    assert_eq!(counts.get::<_, i64>(2), 512);
    telchar::store::retention::reconcile_output_retention(
        fixture.url(),
        &mut backend,
        SystemTime::now(),
    )
    .unwrap();
    assert_eq!(
        client
            .query_one(
                "SELECT count(*) FROM store_leases WHERE state = 'reconciled'",
                &[]
            )
            .unwrap()
            .get::<_, i64>(0),
        600
    );
}

#[test]
fn maintenance_bounds_abandoned_requests_and_advances_past_zero_lease_pages() {
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).unwrap();
    seed_abandoned_requests(&fixture, 300, false);
    fixture.connect().batch_execute("INSERT INTO store_leases (lease_id,owner_kind,owner_id,store_path,purpose,state,nar_size) VALUES ('last-input','request','request-0299','/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-input','input','active',1)").unwrap();
    let (_roots, mut backend) = root_backend();
    for expected_attached in [44_i64, 0] {
        telchar::store::retention::reconcile_output_retention(
            fixture.url(),
            &mut backend,
            SystemTime::now(),
        )
        .unwrap();
        assert_eq!(
            fixture
                .connect()
                .query_one(
                    "SELECT count(*) FROM request_attachments WHERE state = 'attached'",
                    &[]
                )
                .unwrap()
                .get::<_, i64>(0),
            expected_attached
        );
    }
    assert_eq!(
        telchar::persistence::read_store_lease(fixture.url(), "last-input")
            .unwrap()
            .unwrap()
            .state,
        telchar::persistence::StoreLeaseState::Reconciled
    );
}

#[test]
fn maintenance_releases_one_atomic_request_and_skips_locked_attachment() {
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).unwrap();
    seed_abandoned_requests(&fixture, 3, true);
    fixture.connect().batch_execute("INSERT INTO store_leases (lease_id,owner_kind,owner_id,store_path,purpose,state,nar_size) VALUES ('extra-input','request','request-0001','/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-input','input','active',1)").unwrap();
    let mut client = fixture.connect();
    let mut blocker = client.transaction().unwrap();
    blocker.query_one("SELECT request_id FROM request_attachments WHERE request_id = 'request-0000' FOR UPDATE", &[]).unwrap();
    let released =
        telchar::persistence::release_abandoned_request_leases(fixture.url(), 1).unwrap();
    assert_eq!(
        released.len(),
        2,
        "a request larger than the budget remains atomic"
    );
    assert!(
        released
            .iter()
            .all(|lease| lease.owner_id == "request-0001")
    );
    blocker.rollback().unwrap();
    let (_roots, mut backend) = root_backend();
    telchar::store::retention::reconcile_output_retention(
        fixture.url(),
        &mut backend,
        SystemTime::now(),
    )
    .unwrap();
    assert_eq!(
        telchar::persistence::read_store_lease(fixture.url(), "lease-0002")
            .unwrap()
            .unwrap()
            .state,
        telchar::persistence::StoreLeaseState::Active
    );
    telchar::store::retention::reconcile_output_retention(
        fixture.url(),
        &mut backend,
        SystemTime::now(),
    )
    .unwrap();
    assert_eq!(
        telchar::persistence::read_store_lease(fixture.url(), "lease-0002")
            .unwrap()
            .unwrap()
            .state,
        telchar::persistence::StoreLeaseState::Reconciled
    );
}

#[test]
fn startup_and_explicit_released_cleanup_still_drain_backlogs() {
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).unwrap();
    seed_abandoned_requests(&fixture, 300, false);
    let (_roots, mut backend) = root_backend();
    telchar::store::retention::reconcile_startup_retention(
        fixture.url(),
        &mut backend,
        SystemTime::now(),
    )
    .unwrap();
    assert_eq!(
        fixture
            .connect()
            .query_one(
                "SELECT count(*) FROM request_attachments WHERE state = 'attached'",
                &[]
            )
            .unwrap()
            .get::<_, i64>(0),
        0
    );
    fixture.connect().batch_execute("INSERT INTO store_leases (lease_id,owner_kind,owner_id,store_path,purpose,state,created_at,released_at,expires_at)
        SELECT 'released-' || n,'request','request-0000','/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-output','output','released',now() - interval '2 hours',now(),now() - interval '1 hour' FROM generate_series(1,300) n").unwrap();
    telchar::store::retention::reconcile_released_request_leases(fixture.url(), &mut backend)
        .unwrap();
    assert_eq!(
        fixture
            .connect()
            .query_one(
                "SELECT count(*) FROM store_leases WHERE state = 'reconciled'",
                &[]
            )
            .unwrap()
            .get::<_, i64>(0),
        300
    );
}

#[test]
fn maintenance_skips_unresolved_nomad_backlog_without_releasing_its_inputs() {
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).unwrap();
    seed_abandoned_requests(&fixture, 300, true);
    let blocked_derivation = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-backlog.drv";
    fixture.connect().batch_execute("UPDATE build_requests SET derivation_path = '/nix/store/cccccccccccccccccccccccccccccccc-last.drv' WHERE request_id = 'request-0299'").unwrap();
    let kind = telchar::backend::BackendKind::Nomad;
    telchar::persistence::claim_shared_build(
        fixture.url(),
        blocked_derivation,
        &[4; 32],
        "nomad",
        kind,
        kind.capabilities(),
        Some("blocked-job"),
        &["/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-output"],
    )
    .unwrap();
    telchar::persistence::start_shared_build(fixture.url(), blocked_derivation).unwrap();
    let attempt = telchar::persistence::retain_nomad_execution_obligation(
        fixture.url(),
        blocked_derivation,
        "blocked-job",
    )
    .unwrap();
    let (_roots, mut backend) = root_backend();
    telchar::store::retention::reconcile_output_retention(
        fixture.url(),
        &mut backend,
        SystemTime::now(),
    )
    .unwrap();
    assert_eq!(
        fixture
            .connect()
            .query_one(
                "SELECT count(*) FROM store_leases WHERE state = 'active'",
                &[]
            )
            .unwrap()
            .get::<_, i64>(0),
        299
    );
    assert_eq!(
        telchar::persistence::read_store_lease(fixture.url(), "lease-0299")
            .unwrap()
            .unwrap()
            .state,
        telchar::persistence::StoreLeaseState::Reconciled
    );
    telchar::store::retention::reconcile_startup_retention(
        fixture.url(),
        &mut backend,
        SystemTime::now(),
    )
    .unwrap();
    assert_eq!(
        fixture
            .connect()
            .query_one(
                "SELECT count(*) FROM store_leases WHERE state = 'active'",
                &[]
            )
            .unwrap()
            .get::<_, i64>(0),
        299
    );
    telchar::persistence::resolve_nomad_execution_obligation(fixture.url(), attempt).unwrap();
    telchar::store::retention::reconcile_output_retention(
        fixture.url(),
        &mut backend,
        SystemTime::now(),
    )
    .unwrap();
    assert_eq!(
        telchar::persistence::read_store_lease(fixture.url(), "lease-0000")
            .unwrap()
            .unwrap()
            .state,
        telchar::persistence::StoreLeaseState::Reconciled
    );
}

#[test]
fn released_page_index_survives_restart_and_tracks_reconciliation() {
    let mut fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).unwrap();
    seed_abandoned_requests(&fixture, 1, true);
    telchar::persistence::release_abandoned_request_leases(fixture.url(), 1).unwrap();
    fixture.restart();
    telchar::persistence::migrate(fixture.url()).unwrap();
    let index = fixture.connect().query_one("SELECT indisvalid, pg_get_expr(indpred,indrelid) FROM pg_index WHERE indexrelid = 'store_leases_released_request_idx'::regclass", &[]).unwrap();
    assert!(index.get::<_, bool>(0));
    let predicate: String = index.get(1);
    assert!(
        predicate.contains("owner_kind")
            && predicate.contains("request")
            && predicate.contains("released")
    );
    let page =
        telchar::persistence::read_released_request_leases_page(fixture.url(), None, 256).unwrap();
    assert_eq!(page.len(), 1);
    telchar::persistence::reconcile_store_leases(fixture.url(), &[page[0].lease_id.clone()])
        .unwrap();
    assert!(
        telchar::persistence::read_released_request_leases_page(fixture.url(), None, 256)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn repeated_maintenance_ticks_drain_more_than_one_candidate_page_of_requests() {
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).unwrap();
    seed_abandoned_requests(&fixture, 260, true);
    let database = telchar::persistence::Database::connect(fixture.url()).unwrap();
    let (_roots, mut backend) = root_backend();
    for remaining in (0..260_i64).rev() {
        telchar::store::retention::reconcile_output_retention(
            &database,
            &mut backend,
            SystemTime::now(),
        )
        .unwrap();
        assert_eq!(
            fixture
                .connect()
                .query_one(
                    "SELECT count(*) FROM store_leases WHERE state = 'active'",
                    &[]
                )
                .unwrap()
                .get::<_, i64>(0),
            remaining
        );
    }
    assert_eq!(
        fixture
            .connect()
            .query_one(
                "SELECT count(*) FROM store_leases WHERE state = 'reconciled'",
                &[]
            )
            .unwrap()
            .get::<_, i64>(0),
        260
    );
}

#[test]
fn abandoned_release_preserves_singleton_generation_fencing() {
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).unwrap();
    seed_abandoned_requests(&fixture, 2, true);
    let owner = telchar::service::singleton_ownership::SingletonOwnership::acquire(
        fixture.url(),
        Duration::from_secs(20),
    )
    .unwrap();
    let predecessor = owner.database().clone();
    drop(owner);
    let replacement = telchar::service::singleton_ownership::SingletonOwnership::acquire(
        fixture.url(),
        Duration::from_secs(20),
    )
    .unwrap();
    assert!(telchar::persistence::release_abandoned_request_leases(&predecessor, 16).is_err());
    assert_eq!(
        fixture
            .connect()
            .query_one(
                "SELECT count(*) FROM request_attachments WHERE state = 'attached'",
                &[]
            )
            .unwrap()
            .get::<_, i64>(0),
        2
    );
    assert_eq!(
        telchar::persistence::release_abandoned_request_leases(replacement.database(), 16)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        fixture
            .connect()
            .query_one(
                "SELECT count(*) FROM store_leases WHERE state = 'active'",
                &[]
            )
            .unwrap()
            .get::<_, i64>(0),
        1
    );
}

#[test]
fn startup_drains_multiple_released_and_expired_output_pages() {
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).unwrap();
    seed_abandoned_requests(&fixture, 1, false);
    fixture.connect().batch_execute("INSERT INTO store_leases (lease_id,owner_kind,owner_id,store_path,purpose,state,created_at,released_at,expires_at)
        SELECT 'released-' || n,'request','request-0000','/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-output','output','released',now() - interval '2 hours',now(),now() - interval '1 hour' FROM generate_series(1,300) n;
        INSERT INTO store_leases (lease_id,owner_kind,owner_id,store_path,purpose,state,created_at,expires_at)
        SELECT 'expired-' || n,'request','request-0000','/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-output','output','active',now() - interval '2 hours',now() - interval '1 hour' FROM generate_series(1,300) n;").unwrap();
    let (_roots, mut backend) = root_backend();
    telchar::store::retention::reconcile_startup_retention(
        fixture.url(),
        &mut backend,
        SystemTime::now(),
    )
    .unwrap();
    assert_eq!(
        fixture
            .connect()
            .query_one(
                "SELECT count(*) FROM store_leases WHERE state = 'reconciled'",
                &[]
            )
            .unwrap()
            .get::<_, i64>(0),
        600
    );
}
