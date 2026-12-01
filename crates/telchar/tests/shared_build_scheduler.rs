//! Tests shared build scheduler contracts and failure boundaries, including claim.

use telchar_test_support::postgres::PostgresFixture;

use std::sync::Arc;
use std::thread;
use std::time::Duration;

use telchar::backend::BackendKind;
use telchar::service::config::SchedulingLimits;

fn claim(fixture: &PostgresFixture, derivation_path: &str, digest: u8) {
    telchar::persistence::claim_shared_build(
        fixture.url(),
        derivation_path,
        &[digest; 32],
        "local",
        BackendKind::Local,
        BackendKind::Local.capabilities(),
        None,
        &["/nix/store/ffffffffffffffffffffffffffffffff-output"],
    )
    .expect("shared build claims");
}

#[test]
fn saturated_waiters_share_bounded_subject_examinations() {
    let name = "saturated_waiters_share_bounded_subject_examinations";
    if !telchar_test_support::process::is_child(name) {
        let output = telchar_test_support::process::assert_success(
            &mut telchar_test_support::process::command(name),
        );
        let logs = String::from_utf8_lossy(&output.stdout);
        assert!(logs.contains("shared_build.scheduler.decision"), "{logs}");
        assert!(logs.contains("subject_quota_wait_count=1"), "{logs}");
        let summaries = logs
            .lines()
            .filter(|line| line.contains("shared_build.scheduler.decision"))
            .collect::<Vec<_>>();
        assert!(
            summaries.windows(2).all(|pair| pair[0] != pair[1]),
            "unchanged scheduling decisions repeated: {logs}"
        );
        assert!(!logs.contains("alice"), "quota subjects must not be logged");
        return;
    }
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .with_ansi(false)
        .without_time()
        .init();
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).unwrap();
    let active = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-active.drv";
    claim(&fixture, active, 1);
    telchar::persistence::enqueue_shared_build(fixture.url(), active, "alice", 16).unwrap();
    telchar::persistence::start_queued_shared_build(fixture.url(), active, 1).unwrap();
    let paths = (0..8)
        .map(|index| {
            let path = format!("/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-waiter-{index}.drv");
            claim(&fixture, &path, 2);
            telchar::persistence::enqueue_shared_build(fixture.url(), &path, "alice", 16).unwrap();
            path
        })
        .collect::<Vec<_>>();
    let examined = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = Arc::clone(&examined);
    let scheduler = Arc::new(
        telchar::shared_build::scheduler::SharedBuildScheduler::new(
            telchar::persistence::Database::connect(fixture.url()).unwrap(),
            move |_| {
                counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                SchedulingLimits::new(16, 1).unwrap()
            },
        )
        .unwrap(),
    );
    let waiters = paths
        .iter()
        .map(|path| {
            let scheduler = Arc::clone(&scheduler);
            let path = path.clone();
            thread::spawn(move || scheduler.wait_for_admission(&path))
        })
        .collect::<Vec<_>>();
    thread::sleep(Duration::from_millis(600));
    let count = examined.load(std::sync::atomic::Ordering::Relaxed);
    for path in &paths {
        telchar::persistence::complete_shared_build_failure(
            fixture.url(),
            path,
            "fixture-stop",
            &serde_json::json!({}),
            Duration::from_secs(60),
        )
        .unwrap();
    }
    scheduler.capacity_changed();
    for waiter in waiters {
        assert!(waiter.join().unwrap().is_err());
    }
    eprintln!("eight saturated waiters, 600ms: {count} subject examinations");
    assert!(
        count <= 16,
        "blocked waiters repeat scheduling scans: {count}"
    );
}

#[test]
fn scheduler_construction_fails_when_durable_rotation_cannot_be_read() {
    assert!(
        telchar::shared_build::scheduler::SharedBuildScheduler::new(
            telchar::persistence::Database::connect("postgresql://127.0.0.1:1/unavailable")
                .expect("pool config is accepted"),
            |_| SchedulingLimits::new(1, 1).expect("limits are valid"),
        )
        .is_err()
    );
}

#[test]
fn waiting_build_starts_after_subject_capacity_is_released() {
    capacity_release(true);
}

#[test]
fn periodic_recheck_admits_after_missed_capacity_notification() {
    capacity_release(false);
}

fn capacity_release(notify: bool) {
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).expect("migration succeeds");
    let first = "/nix/store/11111111111111111111111111111111-first.drv";
    let second = "/nix/store/22222222222222222222222222222222-second.drv";
    claim(&fixture, first, 1);
    claim(&fixture, second, 2);
    telchar::persistence::enqueue_shared_build(fixture.url(), first, "alice", 2)
        .expect("first build enqueues");
    telchar::persistence::enqueue_shared_build(fixture.url(), second, "alice", 2)
        .expect("second build enqueues");

    let scheduler = Arc::new(
        telchar::shared_build::scheduler::SharedBuildScheduler::new(
            telchar::persistence::Database::connect(fixture.url()).expect("database connects"),
            |_| SchedulingLimits::new(2, 1).expect("limits are valid"),
        )
        .expect("scheduler creates"),
    );
    scheduler
        .wait_for_admission(first)
        .expect("first build starts");

    let waiting_scheduler = Arc::clone(&scheduler);
    let waiting = thread::spawn(move || {
        waiting_scheduler
            .wait_for_admission(second)
            .expect("second build starts")
    });
    thread::sleep(Duration::from_millis(100));
    assert!(
        !waiting.is_finished(),
        "second build started above subject limit"
    );

    telchar::persistence::complete_shared_build_failure(
        fixture.url(),
        first,
        "fixture-complete",
        &serde_json::json!({"stage": "test"}),
        Duration::from_secs(60),
    )
    .expect("first build completes");
    if notify {
        scheduler.capacity_changed();
    }

    assert_eq!(
        waiting.join().expect("waiting thread joins").state,
        telchar::persistence::SharedBuildState::Running
    );
}

#[test]
fn subject_rotation_survives_scheduler_restart() {
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).expect("migration succeeds");
    let alice_first = "/nix/store/66666666666666666666666666666666-alice-first.drv";
    let alice_second = "/nix/store/77777777777777777777777777777777-alice-second.drv";
    let bob_first = "/nix/store/88888888888888888888888888888888-bob-first.drv";
    claim(&fixture, alice_first, 6);
    claim(&fixture, alice_second, 7);
    claim(&fixture, bob_first, 8);
    telchar::persistence::enqueue_shared_build(fixture.url(), alice_first, "alice", 2)
        .expect("Alice first enqueues");

    let scheduler = telchar::shared_build::scheduler::SharedBuildScheduler::new(
        telchar::persistence::Database::connect(fixture.url()).expect("database connects"),
        |_| SchedulingLimits::new(2, 1).expect("limits are valid"),
    )
    .expect("scheduler creates");
    scheduler
        .wait_for_admission(alice_first)
        .expect("Alice first starts");
    drop(scheduler);
    telchar::persistence::complete_shared_build_failure(
        fixture.url(),
        alice_first,
        "fixture-complete",
        &serde_json::json!({"stage": "test"}),
        Duration::from_secs(60),
    )
    .expect("Alice first completes");
    telchar::persistence::enqueue_shared_build(fixture.url(), alice_second, "alice", 2)
        .expect("Alice second enqueues");
    telchar::persistence::enqueue_shared_build(fixture.url(), bob_first, "bob", 1)
        .expect("Bob first enqueues");

    let restarted = telchar::shared_build::scheduler::SharedBuildScheduler::new(
        telchar::persistence::Database::connect(fixture.url()).expect("database connects"),
        |_| SchedulingLimits::new(2, 1).expect("limits are valid"),
    )
    .expect("scheduler restarts");
    let bob = restarted
        .wait_for_admission(bob_first)
        .expect("Bob starts after scheduler restart");
    let alice = telchar::persistence::read_shared_build(fixture.url(), alice_second)
        .expect("Alice second reads")
        .expect("Alice second exists");
    assert!(
        bob.started_at.expect("Bob start time exists")
            <= alice.started_at.expect("Alice start time exists"),
        "persisted rotation must admit Bob before returning to Alice"
    );
}

#[test]
fn concurrent_waiters_for_one_subject_are_admitted() {
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).expect("migration succeeds");
    let builds = [
        "/nix/store/66666666666666666666666666666666-first.drv",
        "/nix/store/77777777777777777777777777777777-second.drv",
        "/nix/store/88888888888888888888888888888888-third.drv",
    ];
    for (index, build) in builds.iter().enumerate() {
        claim(&fixture, build, index as u8 + 6);
        telchar::persistence::enqueue_shared_build(fixture.url(), build, "alice", 8)
            .expect("build enqueues");
    }

    let scheduler = Arc::new(
        telchar::shared_build::scheduler::SharedBuildScheduler::new(
            telchar::persistence::Database::connect(fixture.url()).expect("database connects"),
            |_| SchedulingLimits::new(8, 8).expect("limits are valid"),
        )
        .expect("scheduler creates"),
    );
    let waiters = builds.map(|build| {
        let scheduler = Arc::clone(&scheduler);
        thread::spawn(move || scheduler.wait_for_admission(build))
    });

    for waiter in waiters {
        waiter
            .join()
            .expect("waiter does not panic")
            .expect("build is admitted");
    }
}

#[test]
fn saturated_subject_page_does_not_exclude_later_subject() {
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).expect("migration succeeds");
    for index in 0..257 {
        let path = format!("/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-waiting-{index:03}.drv");
        claim(&fixture, &path, 1);
        telchar::persistence::enqueue_shared_build(
            fixture.url(),
            &path,
            &format!("subject-{index:03}"),
            2,
        )
        .unwrap();
        if index < 256 {
            let active =
                format!("/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-active-{index:03}.drv");
            claim(&fixture, &active, 2);
            telchar::persistence::enqueue_shared_build(
                fixture.url(),
                &active,
                &format!("subject-{index:03}"),
                2,
            )
            .unwrap();
            telchar::persistence::start_queued_shared_build(fixture.url(), &active, 1).unwrap();
        }
    }
    let scheduler = telchar::shared_build::scheduler::SharedBuildScheduler::new(
        telchar::persistence::Database::connect(fixture.url()).unwrap(),
        |_| SchedulingLimits::new(2, 1).unwrap(),
    )
    .unwrap();
    let (sender, receiver) = std::sync::mpsc::channel();
    let waiter =
        thread::spawn(move || {
            sender
                .send(scheduler.wait_for_admission(
                    "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-waiting-256.drv",
                ))
                .unwrap();
        });
    let result = receiver.recv_timeout(Duration::from_secs(10));
    assert!(
        result.is_ok(),
        "later subject starved behind saturated page"
    );
    assert_eq!(
        result.unwrap().unwrap().derivation_path,
        "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-waiting-256.drv"
    );
    waiter.join().unwrap();
}

#[test]
fn saturated_subject_does_not_block_another_subject() {
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).expect("migration succeeds");
    let alice_active = "/nix/store/33333333333333333333333333333333-alice-active.drv";
    let alice_waiting = "/nix/store/44444444444444444444444444444444-alice-waiting.drv";
    let bob_waiting = "/nix/store/55555555555555555555555555555555-bob-waiting.drv";
    claim(&fixture, alice_active, 3);
    claim(&fixture, alice_waiting, 4);
    claim(&fixture, bob_waiting, 5);
    telchar::persistence::enqueue_shared_build(fixture.url(), alice_active, "alice", 2)
        .expect("active Alice build enqueues");
    telchar::persistence::enqueue_shared_build(fixture.url(), alice_waiting, "alice", 2)
        .expect("waiting Alice build enqueues");
    telchar::persistence::enqueue_shared_build(fixture.url(), bob_waiting, "bob", 2)
        .expect("Bob build enqueues");
    telchar::persistence::start_queued_shared_build(fixture.url(), alice_active, 1)
        .expect("Alice build starts");

    let scheduler = telchar::shared_build::scheduler::SharedBuildScheduler::new(
        telchar::persistence::Database::connect(fixture.url()).expect("database connects"),
        |_| SchedulingLimits::new(2, 1).expect("limits are valid"),
    )
    .expect("scheduler creates");
    assert_eq!(
        scheduler
            .wait_for_admission(bob_waiting)
            .expect("Bob build starts")
            .derivation_path,
        bob_waiting
    );
    assert_eq!(
        telchar::persistence::read_shared_build(fixture.url(), alice_waiting)
            .expect("Alice build reads")
            .expect("Alice build exists")
            .state,
        telchar::persistence::SharedBuildState::Claimed
    );
}

#[test]
fn ownership_recovery_blocks_queued_dispatch_even_after_database_returns() {
    let mut fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).unwrap();
    let owner = Arc::new(
        telchar::service::singleton_ownership::SingletonOwnership::acquire(
            fixture.url(),
            Duration::from_secs(10),
        )
        .unwrap(),
    );
    let path = "/nix/store/99999999999999999999999999999999-paused.drv";
    claim(&fixture, path, 9);
    telchar::persistence::enqueue_shared_build(owner.database(), path, "alice", 1).unwrap();
    let scheduler = telchar::shared_build::scheduler::SharedBuildScheduler::new(
        owner.database().clone().with_ownership(&owner),
        |_| SchedulingLimits::new(1, 1).unwrap(),
    )
    .unwrap();
    fixture.stop();
    assert!(owner.renew().is_err());
    fixture.restart();
    let waiting = thread::spawn(move || scheduler.wait_for_admission(path));
    thread::sleep(Duration::from_millis(150));
    assert!(!waiting.is_finished());
    assert_eq!(
        telchar::persistence::read_shared_build(fixture.url(), path)
            .unwrap()
            .unwrap()
            .state,
        telchar::persistence::SharedBuildState::Claimed
    );
    owner.verify().unwrap();
    thread::sleep(Duration::from_millis(50));
    assert!(
        !waiting.is_finished(),
        "read-only verification resumed queued dispatch"
    );
    // Replacing a stale application connection may itself observe uncertainty after
    // the first renewal; keep the real renewal worker active for that observation.
    let renewal = owner.with_renewal(Duration::from_millis(100)).unwrap();
    assert_eq!(
        waiting.join().unwrap().unwrap().state,
        telchar::persistence::SharedBuildState::Running
    );
    drop(renewal);
}

#[test]
fn request_chain_priority_overrides_subject_node_fifo() {
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).unwrap();
    let low = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-low.drv";
    let high = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-high.drv";
    let scheduler = telchar::shared_build::scheduler::SharedBuildScheduler::new(
        telchar::persistence::Database::connect(fixture.url()).unwrap(),
        |_| SchedulingLimits::new(8, 1).unwrap(),
    )
    .unwrap();
    let _low = scheduler.register_request_node("graph", low, 1).unwrap();
    let _high = scheduler.register_request_node("graph", high, 5).unwrap();
    for (index, path) in [low, high].iter().enumerate() {
        claim(&fixture, path, index as u8 + 1);
        telchar::persistence::enqueue_shared_build(fixture.url(), path, "alice", 8).unwrap();
    }
    // Waiting on an already-admitted node triggers examination without a hung
    // waiter if the wrong queued node wins.
    let trigger = "/nix/store/cccccccccccccccccccccccccccccccc-trigger.drv";
    claim(&fixture, trigger, 3);
    telchar::persistence::enqueue_shared_build(fixture.url(), trigger, "bob", 8).unwrap();
    scheduler.wait_for_admission(trigger).unwrap();
    assert_eq!(
        telchar::persistence::read_shared_build(fixture.url(), high)
            .unwrap()
            .unwrap()
            .state,
        telchar::persistence::SharedBuildState::Running
    );
    assert_eq!(
        telchar::persistence::read_shared_build(fixture.url(), low)
            .unwrap()
            .unwrap()
            .state,
        telchar::persistence::SharedBuildState::Claimed
    );
}

#[test]
fn request_with_fewer_running_nodes_wins_even_over_older_request_priority() {
    request_ranking_case(true);
}

#[test]
fn equally_busy_requests_use_fifo_before_chain_priority() {
    request_ranking_case(false);
}

fn request_ranking_case(with_running: bool) {
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).unwrap();
    let active = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-active.drv";
    let older = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-older.drv";
    let newer = "/nix/store/cccccccccccccccccccccccccccccccc-newer.drv";
    let trigger = "/nix/store/dddddddddddddddddddddddddddddddd-trigger.drv";
    let scheduler = telchar::shared_build::scheduler::SharedBuildScheduler::new(
        telchar::persistence::Database::connect(fixture.url()).unwrap(),
        move |_| SchedulingLimits::new(8, if with_running { 2 } else { 1 }).unwrap(),
    )
    .unwrap();
    let _active = scheduler.register_request_node("older", active, 1).unwrap();
    let _older = scheduler
        .register_request_node("older", older, if with_running { 99 } else { 1 })
        .unwrap();
    let _newer = scheduler
        .register_request_node("newer", newer, if with_running { 1 } else { 99 })
        .unwrap();
    if with_running {
        claim(&fixture, active, 1);
        telchar::persistence::enqueue_shared_build(fixture.url(), active, "alice", 8).unwrap();
        telchar::persistence::start_queued_shared_build(fixture.url(), active, 2).unwrap();
        // Collecting nodes still occupy a slot and must count for request fairness.
        telchar::persistence::collect_shared_build(fixture.url(), active).unwrap();
    }
    for (index, path) in [older, newer, trigger].iter().enumerate() {
        claim(&fixture, path, index as u8 + 2);
        telchar::persistence::enqueue_shared_build(
            fixture.url(),
            path,
            if *path == trigger { "bob" } else { "alice" },
            8,
        )
        .unwrap();
    }
    scheduler.wait_for_admission(trigger).unwrap();
    let expected = if with_running { newer } else { older };
    let other = if with_running { older } else { newer };
    assert_eq!(
        telchar::persistence::read_shared_build(fixture.url(), expected)
            .unwrap()
            .unwrap()
            .state,
        telchar::persistence::SharedBuildState::Running
    );
    assert_eq!(
        telchar::persistence::read_shared_build(fixture.url(), other)
            .unwrap()
            .unwrap()
            .state,
        telchar::persistence::SharedBuildState::Claimed
    );
}

#[test]
fn coalesced_node_uses_maximum_needing_request_priority_and_drop_removes_it() {
    coalesced_priority(false);
    coalesced_priority(true);
}

fn coalesced_priority(drop_follower: bool) {
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).unwrap();
    let own = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-own.drv";
    let shared = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-shared.drv";
    let trigger = "/nix/store/cccccccccccccccccccccccccccccccc-trigger.drv";
    let scheduler = telchar::shared_build::scheduler::SharedBuildScheduler::new(
        telchar::persistence::Database::connect(fixture.url()).unwrap(),
        |_| SchedulingLimits::new(8, 1).unwrap(),
    )
    .unwrap();
    let _own = scheduler.register_request_node("older", own, 5).unwrap();
    let _shared = scheduler.register_request_node("older", shared, 1).unwrap();
    let follower = scheduler
        .register_request_node("follower", shared, 9)
        .unwrap();
    let follower = if drop_follower {
        drop(follower);
        None
    } else {
        Some(follower)
    };
    for (index, path) in [own, shared, trigger].iter().enumerate() {
        claim(&fixture, path, index as u8 + 1);
        telchar::persistence::enqueue_shared_build(
            fixture.url(),
            path,
            if *path == trigger { "bob" } else { "alice" },
            8,
        )
        .unwrap();
    }
    scheduler.wait_for_admission(trigger).unwrap();
    let expected = if drop_follower { own } else { shared };
    assert_eq!(
        telchar::persistence::read_shared_build(fixture.url(), expected)
            .unwrap()
            .unwrap()
            .state,
        telchar::persistence::SharedBuildState::Running
    );
    drop(follower);
}

#[test]
fn registered_unready_high_priority_node_does_not_block_queued_node() {
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).unwrap();
    let ready = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-ready.drv";
    let unready = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-unready.drv";
    let scheduler = telchar::shared_build::scheduler::SharedBuildScheduler::new(
        telchar::persistence::Database::connect(fixture.url()).unwrap(),
        |_| SchedulingLimits::new(8, 1).unwrap(),
    )
    .unwrap();
    let _ready = scheduler.register_request_node("graph", ready, 1).unwrap();
    let _unready = scheduler
        .register_request_node("graph", unready, 99)
        .unwrap();
    claim(&fixture, unready, 1);
    claim(&fixture, ready, 2);
    telchar::persistence::enqueue_shared_build(fixture.url(), ready, "alice", 8).unwrap();
    assert_eq!(
        scheduler.wait_for_admission(ready).unwrap().derivation_path,
        ready
    );
    assert_eq!(
        telchar::persistence::read_shared_build(fixture.url(), unready)
            .unwrap()
            .unwrap()
            .state,
        telchar::persistence::SharedBuildState::Claimed
    );
}

#[test]
fn coalesced_running_node_counts_for_needing_request_even_when_other_subject_owns_it() {
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).unwrap();
    let shared = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-shared.drv";
    let older = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-older.drv";
    let newer = "/nix/store/cccccccccccccccccccccccccccccccc-newer.drv";
    let trigger = "/nix/store/dddddddddddddddddddddddddddddddd-trigger.drv";
    let scheduler = telchar::shared_build::scheduler::SharedBuildScheduler::new(
        telchar::persistence::Database::connect(fixture.url()).unwrap(),
        |_| SchedulingLimits::new(8, 1).unwrap(),
    )
    .unwrap();
    let _shared = scheduler.register_request_node("older", shared, 1).unwrap();
    let _older = scheduler.register_request_node("older", older, 99).unwrap();
    let _newer = scheduler.register_request_node("newer", newer, 1).unwrap();
    for (index, path) in [shared, older, newer, trigger].iter().enumerate() {
        claim(&fixture, path, index as u8 + 1);
        let subject = if *path == shared {
            "producer"
        } else if *path == trigger {
            "bob"
        } else {
            "alice"
        };
        telchar::persistence::enqueue_shared_build(fixture.url(), path, subject, 8).unwrap();
    }
    telchar::persistence::start_queued_shared_build(fixture.url(), shared, 1).unwrap();
    scheduler.wait_for_admission(trigger).unwrap();
    assert_eq!(
        telchar::persistence::read_shared_build(fixture.url(), newer)
            .unwrap()
            .unwrap()
            .state,
        telchar::persistence::SharedBuildState::Running
    );
    assert_eq!(
        telchar::persistence::read_shared_build(fixture.url(), older)
            .unwrap()
            .unwrap()
            .state,
        telchar::persistence::SharedBuildState::Claimed
    );
}

#[test]
fn request_fifo_remains_stable_after_its_first_node_finishes() {
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).unwrap();
    let first = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-first.drv";
    let newer = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-newer.drv";
    let next = "/nix/store/cccccccccccccccccccccccccccccccc-next.drv";
    let trigger = "/nix/store/dddddddddddddddddddddddddddddddd-trigger.drv";
    let scheduler = telchar::shared_build::scheduler::SharedBuildScheduler::new(
        telchar::persistence::Database::connect(fixture.url()).unwrap(),
        |_| SchedulingLimits::new(8, 1).unwrap(),
    )
    .unwrap();
    let _first = scheduler.register_request_node("older", first, 1).unwrap();
    let _next = scheduler.register_request_node("older", next, 1).unwrap();
    let _newer = scheduler.register_request_node("newer", newer, 99).unwrap();
    for (index, path) in [first, newer, next].iter().enumerate() {
        claim(&fixture, path, index as u8 + 1);
        telchar::persistence::enqueue_shared_build(fixture.url(), path, "alice", 8).unwrap();
    }
    scheduler.wait_for_admission(first).unwrap();
    telchar::persistence::complete_shared_build_failure(
        fixture.url(),
        first,
        "fixture",
        &serde_json::json!({}),
        Duration::from_secs(60),
    )
    .unwrap();
    claim(&fixture, trigger, 4);
    telchar::persistence::enqueue_shared_build(fixture.url(), trigger, "bob", 8).unwrap();
    scheduler.capacity_changed();
    scheduler.wait_for_admission(trigger).unwrap();
    // Rotation stopped after Bob; force the next examination before inspecting Alice.
    scheduler.capacity_changed();
    scheduler.wait_for_admission(trigger).unwrap();
    assert_eq!(
        telchar::persistence::read_shared_build(fixture.url(), next)
            .unwrap()
            .unwrap()
            .state,
        telchar::persistence::SharedBuildState::Running
    );
    assert_eq!(
        telchar::persistence::read_shared_build(fixture.url(), newer)
            .unwrap()
            .unwrap()
            .state,
        telchar::persistence::SharedBuildState::Claimed
    );
}

#[test]
fn ready_cohort_priority_survives_inverted_preparation_order() {
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).unwrap();
    let low = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-low.drv";
    let high = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-high.drv";
    let trigger = "/nix/store/cccccccccccccccccccccccccccccccc-trigger.drv";
    let scheduler = telchar::shared_build::scheduler::SharedBuildScheduler::new(
        telchar::persistence::Database::connect(fixture.url()).unwrap(),
        |_| SchedulingLimits::new(8, 1).unwrap(),
    )
    .unwrap();
    let _low = scheduler.register_request_node("graph", low, 1).unwrap();
    let _high = scheduler.register_request_node("graph", high, 5).unwrap();
    claim(&fixture, low, 1);
    claim(&fixture, high, 2);
    claim(&fixture, trigger, 3);
    let mut preparations = scheduler.stage_ready_nodes(&[low, high]).unwrap();
    let high_preparation = preparations.pop().unwrap();
    let low_preparation = preparations.pop().unwrap();
    // The lower-priority worker finishes preparing while the higher-priority
    // worker is still retaining inputs. An independent subject drives admission.
    telchar::persistence::enqueue_shared_build(fixture.url(), low, "alice", 8).unwrap();
    drop(low_preparation);
    telchar::persistence::enqueue_shared_build(fixture.url(), trigger, "bob", 8).unwrap();
    scheduler.wait_for_admission(trigger).unwrap();
    assert_eq!(
        telchar::persistence::read_shared_build(fixture.url(), low)
            .unwrap()
            .unwrap()
            .state,
        telchar::persistence::SharedBuildState::Claimed,
        "a partially prepared ready cohort must not consume its sole slot"
    );
    telchar::persistence::enqueue_shared_build(fixture.url(), high, "alice", 8).unwrap();
    drop(high_preparation);
    scheduler.capacity_changed();
    scheduler.wait_for_admission(trigger).unwrap();
    assert_eq!(
        telchar::persistence::read_shared_build(fixture.url(), high)
            .unwrap()
            .unwrap()
            .state,
        telchar::persistence::SharedBuildState::Running
    );
    assert_eq!(
        telchar::persistence::read_shared_build(fixture.url(), low)
            .unwrap()
            .unwrap()
            .state,
        telchar::persistence::SharedBuildState::Claimed
    );
}

#[test]
fn saturated_admission_observes_request_cancellation() {
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).unwrap();
    let active = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-active.drv";
    let queued = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-queued.drv";
    for (index, path) in [active, queued].iter().enumerate() {
        claim(&fixture, path, index as u8 + 1);
        telchar::persistence::enqueue_shared_build(fixture.url(), path, "alice", 8).unwrap();
    }
    telchar::persistence::start_queued_shared_build(fixture.url(), active, 1).unwrap();
    let scheduler = telchar::shared_build::scheduler::SharedBuildScheduler::new(
        telchar::persistence::Database::connect(fixture.url()).unwrap(),
        |_| SchedulingLimits::new(8, 1).unwrap(),
    )
    .unwrap();
    let (cancel, cancellation) = std::sync::mpsc::channel();
    let (checking, checked) = std::sync::mpsc::sync_channel(1);
    let (finished, completion) = std::sync::mpsc::sync_channel(1);
    thread::scope(|scope| {
        let scheduler = &scheduler;
        let waiter = scope.spawn(move || {
            let result = scheduler.wait_for_admission_with_cancellation(queued, &mut || {
                let cancelled = cancellation.try_recv().is_ok();
                let _ = checking.try_send(());
                Ok(cancelled)
            });
            finished.send(()).unwrap();
            result
        });
        checked.recv_timeout(Duration::from_secs(2)).unwrap();
        cancel.send(()).unwrap();
        let stopped = completion.recv_timeout(Duration::from_secs(2)).is_ok();
        // Always terminate a broken waiter so this regression fails, not hangs.
        telchar::persistence::complete_shared_build_failure(
            fixture.url(),
            queued,
            "fixture-stop",
            &serde_json::json!({}),
            Duration::from_secs(60),
        )
        .unwrap();
        scheduler.capacity_changed();
        let result = waiter.join().unwrap();
        assert!(
            stopped,
            "cancelled saturated admission must stop without capacity release"
        );
        assert_eq!(
            result.unwrap_err().kind(),
            std::io::ErrorKind::ConnectionAborted
        );
    });
}

#[test]
fn partial_ready_cohort_does_not_block_unrelated_request_or_subject() {
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).unwrap();
    let staged = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-staged.drv";
    let preparing = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-preparing.drv";
    let unrelated = "/nix/store/cccccccccccccccccccccccccccccccc-unrelated.drv";
    let other_subject = "/nix/store/dddddddddddddddddddddddddddddddd-other.drv";
    let scheduler = telchar::shared_build::scheduler::SharedBuildScheduler::new(
        telchar::persistence::Database::connect(fixture.url()).unwrap(),
        |_| SchedulingLimits::new(8, 1).unwrap(),
    )
    .unwrap();
    let preparations = scheduler.stage_ready_nodes(&[staged, preparing]).unwrap();
    for (index, path) in [staged, unrelated, other_subject].iter().enumerate() {
        claim(&fixture, path, index as u8 + 1);
        telchar::persistence::enqueue_shared_build(
            fixture.url(),
            path,
            if *path == other_subject {
                "bob"
            } else {
                "alice"
            },
            8,
        )
        .unwrap();
    }
    assert_eq!(
        scheduler
            .wait_for_admission(unrelated)
            .unwrap()
            .derivation_path,
        unrelated
    );
    assert_eq!(
        scheduler
            .wait_for_admission(other_subject)
            .unwrap()
            .derivation_path,
        other_subject
    );
    assert_eq!(
        telchar::persistence::read_shared_build(fixture.url(), staged)
            .unwrap()
            .unwrap()
            .state,
        telchar::persistence::SharedBuildState::Claimed
    );
    drop(preparations);
}

#[test]
fn overlapping_ready_cohorts_release_on_follower_and_failed_preparation_drop() {
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).unwrap();
    let shared = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-shared.drv";
    let failed = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-failed.drv";
    let scheduler = telchar::shared_build::scheduler::SharedBuildScheduler::new(
        telchar::persistence::Database::connect(fixture.url()).unwrap(),
        |_| SchedulingLimits::new(8, 1).unwrap(),
    )
    .unwrap();
    let mut leader = scheduler.stage_ready_nodes(&[shared]).unwrap();
    let mut follower = scheduler.stage_ready_nodes(&[shared, failed]).unwrap();
    claim(&fixture, shared, 1);
    telchar::persistence::enqueue_shared_build(fixture.url(), shared, "alice", 8).unwrap();
    drop(leader.pop()); // leader queued
    let failed_preparation = follower.pop().unwrap();
    drop(follower.pop()); // follower must not wait for shared completion while staging
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _preparation = failed_preparation;
        panic!("fixture resource setup failed");
    }));
    assert_eq!(
        scheduler
            .wait_for_admission(shared)
            .unwrap()
            .derivation_path,
        shared
    );
}

fn examine_queue(scheduler: &telchar::shared_build::scheduler::SharedBuildScheduler, path: &str) {
    scheduler.capacity_changed();
    let mut checks = 0;
    let _ = scheduler.wait_for_admission_with_cancellation(path, &mut || {
        checks += 1;
        Ok(checks > 1)
    });
}

fn finish_queued_fixture(fixture: &PostgresFixture, path: &str) {
    telchar::persistence::complete_shared_build_failure(
        fixture.url(),
        path,
        "fixture-stop",
        &serde_json::json!({}),
        Duration::from_secs(60),
    )
    .unwrap();
}

#[test]
fn producer_locality_bounds_fifo_bypasses_under_sustained_arrivals() {
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).unwrap();
    let scheduler = telchar::shared_build::scheduler::SharedBuildScheduler::new(
        telchar::persistence::Database::connect(fixture.url()).unwrap(),
        |_| SchedulingLimits::new(16, 1).unwrap(),
    )
    .unwrap();
    let oldest = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-oldest.drv";
    claim(&fixture, oldest, 1);
    telchar::persistence::enqueue_shared_build(fixture.url(), oldest, "alice", 16).unwrap();
    for index in 0..4 {
        let path = format!("/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-local-{index}.drv");
        claim(&fixture, &path, index + 2);
        let _affinity = scheduler.register_producer_affinity(&path, Box::new(|| true));
        telchar::persistence::enqueue_shared_build(fixture.url(), &path, "alice", 16).unwrap();
        examine_queue(&scheduler, oldest);
        let old_state = telchar::persistence::read_shared_build(fixture.url(), oldest)
            .unwrap()
            .unwrap()
            .state;
        if index < 3 {
            assert_eq!(old_state, telchar::persistence::SharedBuildState::Claimed);
            assert_eq!(
                telchar::persistence::read_shared_build(fixture.url(), &path)
                    .unwrap()
                    .unwrap()
                    .state,
                telchar::persistence::SharedBuildState::Running
            );
            finish_queued_fixture(&fixture, &path);
        } else {
            assert_eq!(old_state, telchar::persistence::SharedBuildState::Running);
        }
    }
}

#[test]
fn producer_locality_stays_below_request_fairness_and_rechecks_availability() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).unwrap();
    let scheduler = telchar::shared_build::scheduler::SharedBuildScheduler::new(
        telchar::persistence::Database::connect(fixture.url()).unwrap(),
        |_| SchedulingLimits::new(16, 1).unwrap(),
    )
    .unwrap();
    let paths = [
        "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-first.drv",
        "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-second.drv",
        "/nix/store/cccccccccccccccccccccccccccccccc-other-request.drv",
    ];
    let _first = scheduler
        .register_request_node("first-request", paths[0], 1)
        .unwrap();
    let _second = scheduler
        .register_request_node("first-request", paths[1], 1)
        .unwrap();
    let _other = scheduler
        .register_request_node("other-request", paths[2], 100)
        .unwrap();
    let available = Arc::new(AtomicBool::new(true));
    let current = available.clone();
    let affinity = scheduler
        .register_producer_affinity(paths[1], Box::new(move || current.load(Ordering::SeqCst)));
    let _other_affinity = scheduler.register_producer_affinity(paths[2], Box::new(|| true));
    for (index, path) in paths.iter().enumerate() {
        claim(&fixture, path, index as u8 + 1);
        telchar::persistence::enqueue_shared_build(fixture.url(), path, "alice", 16).unwrap();
    }
    // A now-unavailable producer must not change the baseline tie.
    available.store(false, Ordering::SeqCst);
    examine_queue(&scheduler, paths[0]);
    assert_eq!(
        telchar::persistence::read_shared_build(fixture.url(), paths[0])
            .unwrap()
            .unwrap()
            .state,
        telchar::persistence::SharedBuildState::Running
    );
    finish_queued_fixture(&fixture, paths[0]);
    available.store(true, Ordering::SeqCst);
    // The older request still dominates the much longer affinity-bearing request.
    examine_queue(&scheduler, paths[1]);
    assert_eq!(
        telchar::persistence::read_shared_build(fixture.url(), paths[1])
            .unwrap()
            .unwrap()
            .state,
        telchar::persistence::SharedBuildState::Running
    );
    drop(affinity);
}

#[test]
fn producer_locality_boosts_ready_chain_but_not_subject_rotation() {
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).unwrap();
    let scheduler = telchar::shared_build::scheduler::SharedBuildScheduler::new(
        telchar::persistence::Database::connect(fixture.url()).unwrap(),
        |_| SchedulingLimits::new(16, 1).unwrap(),
    )
    .unwrap();
    let a = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-a.drv";
    let b = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-b.drv";
    let c = "/nix/store/cccccccccccccccccccccccccccccccc-c.drv";
    let _a = scheduler
        .register_request_node("alice-request", a, 1)
        .unwrap();
    let _b = scheduler
        .register_request_node("alice-request", b, 1)
        .unwrap();
    let _b_affinity = scheduler.register_producer_affinity(b, Box::new(|| true));
    for (index, (path, subject)) in [(a, "alice"), (b, "alice"), (c, "bob")].iter().enumerate() {
        claim(&fixture, path, index as u8 + 1);
        telchar::persistence::enqueue_shared_build(fixture.url(), path, subject, 16).unwrap();
    }
    examine_queue(&scheduler, b);
    assert_eq!(
        telchar::persistence::read_shared_build(fixture.url(), b)
            .unwrap()
            .unwrap()
            .state,
        telchar::persistence::SharedBuildState::Running
    );
    assert_eq!(
        telchar::persistence::read_shared_build(fixture.url(), c)
            .unwrap()
            .unwrap()
            .state,
        telchar::persistence::SharedBuildState::Running
    );
    assert_eq!(
        telchar::persistence::read_shared_build(fixture.url(), a)
            .unwrap()
            .unwrap()
            .state,
        telchar::persistence::SharedBuildState::Claimed
    );
}

#[test]
fn registered_locality_forces_oldest_not_longest_chain_after_three_bypasses() {
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).unwrap();
    let scheduler = telchar::shared_build::scheduler::SharedBuildScheduler::new(
        telchar::persistence::Database::connect(fixture.url()).unwrap(),
        |_| SchedulingLimits::new(16, 1).unwrap(),
    )
    .unwrap();
    let oldest = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-oldest.drv";
    let baseline = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-chain.drv";
    let _old = scheduler
        .register_request_node("request", oldest, 0)
        .unwrap();
    let _baseline = scheduler
        .register_request_node("request", baseline, 1)
        .unwrap();
    for (index, path) in [oldest, baseline].iter().enumerate() {
        claim(&fixture, path, index as u8 + 1);
        telchar::persistence::enqueue_shared_build(fixture.url(), path, "alice", 16).unwrap();
    }
    for index in 0..4 {
        let path = format!("/nix/store/cccccccccccccccccccccccccccccccc-local-{index}.drv");
        let _node = scheduler
            .register_request_node("request", &path, 1)
            .unwrap();
        let _affinity = scheduler.register_producer_affinity(&path, Box::new(|| true));
        claim(&fixture, &path, index + 3);
        telchar::persistence::enqueue_shared_build(fixture.url(), &path, "alice", 16).unwrap();
        examine_queue(&scheduler, oldest);
        if index < 3 {
            assert_eq!(
                telchar::persistence::read_shared_build(fixture.url(), &path)
                    .unwrap()
                    .unwrap()
                    .state,
                telchar::persistence::SharedBuildState::Running
            );
            finish_queued_fixture(&fixture, &path);
        } else {
            assert_eq!(
                telchar::persistence::read_shared_build(fixture.url(), oldest)
                    .unwrap()
                    .unwrap()
                    .state,
                telchar::persistence::SharedBuildState::Running
            );
        }
        assert_eq!(
            telchar::persistence::read_shared_build(fixture.url(), baseline)
                .unwrap()
                .unwrap()
                .state,
            telchar::persistence::SharedBuildState::Claimed
        );
    }
}

#[test]
fn dropping_one_queue_hint_preserves_another_but_last_drop_restores_fifo() {
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).unwrap();
    let scheduler = telchar::shared_build::scheduler::SharedBuildScheduler::new(
        telchar::persistence::Database::connect(fixture.url()).unwrap(),
        |_| SchedulingLimits::new(16, 1).unwrap(),
    )
    .unwrap();
    let paths = [
        "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-first.drv",
        "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-second.drv",
    ];
    let one = scheduler.register_producer_affinity(paths[1], Box::new(|| true));
    let two = scheduler.register_producer_affinity(paths[1], Box::new(|| true));
    drop(one);
    for (index, path) in paths.iter().enumerate() {
        claim(&fixture, path, index as u8 + 1);
        telchar::persistence::enqueue_shared_build(fixture.url(), path, "alice", 16).unwrap();
    }
    examine_queue(&scheduler, paths[1]);
    assert_eq!(
        telchar::persistence::read_shared_build(fixture.url(), paths[1])
            .unwrap()
            .unwrap()
            .state,
        telchar::persistence::SharedBuildState::Running
    );
    drop(two);
    finish_queued_fixture(&fixture, paths[1]);
    let last = scheduler.register_producer_affinity(paths[0], Box::new(|| true));
    drop(last);
    examine_queue(&scheduler, paths[0]);
    assert_eq!(
        telchar::persistence::read_shared_build(fixture.url(), paths[0])
            .unwrap()
            .unwrap()
            .state,
        telchar::persistence::SharedBuildState::Running
    );
}

#[test]
fn affinity_dormant_placement_yields_to_durable_fifo_fence_then_resumes() {
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).unwrap();
    let child = "/nix/store/cccccccccccccccccccccccccccccccc-placement.drv";
    let older = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-older.drv";
    let scheduler = telchar::shared_build::scheduler::SharedBuildScheduler::new(
        telchar::persistence::Database::connect(fixture.url()).unwrap(),
        |_| SchedulingLimits::new(16, 1).unwrap(),
    )
    .unwrap();
    for (index, path) in [child, older].iter().enumerate() {
        telchar::persistence::claim_shared_build(
            fixture.url(),
            path,
            &[index as u8 + 1; 32],
            "nomad",
            BackendKind::Nomad,
            BackendKind::Nomad.capabilities(),
            Some(path),
            &["/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-output"],
        )
        .unwrap();
        telchar::persistence::enqueue_shared_build(fixture.url(), path, "alice", 16).unwrap();
    }
    telchar::persistence::start_queued_shared_build(fixture.url(), child, 1).unwrap();
    let attempt = telchar::persistence::read_shared_build_attempt(fixture.url(), child)
        .unwrap()
        .unwrap();
    telchar::persistence::record_speculative_deadline(
        fixture.url(),
        attempt.attempt_id,
        Duration::from_secs(300),
    )
    .unwrap();
    telchar::persistence::retry_shared_build(
        fixture.url(),
        child,
        child,
        "placement-next",
        "speculative-placement-withdrawn",
        &serde_json::json!({}),
    )
    .unwrap();
    let _old = scheduler
        .register_request_node("request", older, 1)
        .unwrap();
    let _child = scheduler
        .register_request_node("request", child, 1)
        .unwrap();
    let _affinity = scheduler.register_producer_affinity(child, Box::new(|| true));
    examine_queue(&scheduler, older);
    assert_eq!(
        telchar::persistence::read_shared_build(fixture.url(), older)
            .unwrap()
            .unwrap()
            .state,
        telchar::persistence::SharedBuildState::Running
    );
    assert!(telchar::persistence::shared_build_waits_for_placement(fixture.url(), child).unwrap());
    finish_queued_fixture(&fixture, older);
    scheduler.capacity_changed();
    scheduler.wait_for_admission(child).unwrap();
    assert!(!telchar::persistence::shared_build_waits_for_placement(fixture.url(), child).unwrap());
}
