//! Tests shared build registry contracts and failure boundaries, including identical connected builds share one execution.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;

use telchar::backend::{BuildResult, BuildStatus, OutputTrust};
use telchar::shared_build::{SharedBuildAccess, SharedBuildRegistry, SharedBuildTerminalFailure};

#[test]
fn identical_connected_builds_share_one_execution() {
    let registry = Arc::new(SharedBuildRegistry::new());
    let executions = Arc::new(AtomicUsize::new(0));
    let barrier = Arc::new(Barrier::new(3));

    let follower_notifications = Arc::new(AtomicUsize::new(0));
    let results = thread::scope(|scope| {
        let mut handles = Vec::new();
        for _ in 0..2 {
            let registry = Arc::clone(&registry);
            let executions = Arc::clone(&executions);
            let barrier = Arc::clone(&barrier);
            let follower_notifications = Arc::clone(&follower_notifications);
            handles.push(scope.spawn(move || {
                barrier.wait();
                registry
                    .execute_or_wait_with_follower(
                        "shared-build",
                        || {
                            follower_notifications.fetch_add(1, Ordering::SeqCst);
                        },
                        || {
                            executions.fetch_add(1, Ordering::SeqCst);
                            thread::sleep(Duration::from_millis(50));
                            successful_result()
                        },
                    )
                    .expect("shared build succeeds")
            }));
        }
        barrier.wait();
        handles
            .into_iter()
            .map(|handle| handle.join().expect("build thread joins"))
            .collect::<Vec<_>>()
    });

    assert_eq!(executions.load(Ordering::SeqCst), 1);
    assert_eq!(follower_notifications.load(Ordering::SeqCst), 1);
    assert_eq!(results[0], results[1]);
    assert_eq!(registry.active_build_count(), 0);
}

#[test]
fn thousand_concurrent_requests_coalesce_into_one_in_flight_build() {
    const REQUESTS: usize = 1_000;
    const WORKERS: usize = 16;
    let registry = SharedBuildRegistry::new();
    let acquisitions = thread::scope(|scope| {
        let handles = (0..WORKERS)
            .map(|worker| {
                let registry = &registry;
                scope.spawn(move || {
                    (worker..REQUESTS)
                        .step_by(WORKERS)
                        .map(|_| registry.acquire("large-fan-in"))
                        .collect::<Vec<_>>()
                })
            })
            .collect::<Vec<_>>();
        handles
            .into_iter()
            .flat_map(|handle| handle.join().expect("acquisitions join"))
            .collect::<Vec<_>>()
    });
    assert_eq!(acquisitions.len(), REQUESTS);
    let mut leaders = Vec::new();
    let mut followers = (0..WORKERS).map(|_| Vec::new()).collect::<Vec<_>>();
    let mut follower_count = 0;
    for access in acquisitions {
        match access {
            SharedBuildAccess::Leader(leader) => leaders.push(leader),
            SharedBuildAccess::Follower(follower) => {
                followers[follower_count % WORKERS].push(follower);
                follower_count += 1;
            }
        }
    }
    assert_eq!(leaders.len(), 1);
    assert_eq!(follower_count, REQUESTS - 1);
    assert_eq!(registry.active_build_count(), 1);
    let leader = leaders.pop().expect("one leader");
    let expected = successful_result();
    thread::scope(|scope| {
        let handles = followers
            .into_iter()
            .map(|followers| {
                let expected = &expected;
                scope.spawn(move || {
                    for follower in followers {
                        assert_eq!(
                            follower.wait_timeout(Duration::from_secs(5)),
                            Some(expected.clone())
                        );
                    }
                })
            })
            .collect::<Vec<_>>();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while registry.waiting_follower_count() != WORKERS {
            assert!(
                std::time::Instant::now() < deadline,
                "all worker threads did not begin waiting"
            );
            thread::yield_now();
        }
        assert_eq!(leader.complete(expected.clone()), expected);
        for handle in handles {
            handle.join().expect("followers receive shared result");
        }
    });

    assert_eq!(registry.active_build_count(), 0);
    assert_eq!(registry.waiting_follower_count(), 0);
}

#[test]
fn shared_failure_wakes_all_waiters_and_later_request_can_execute() {
    let registry = Arc::new(SharedBuildRegistry::new());
    let barrier = Arc::new(Barrier::new(3));

    let failures = thread::scope(|scope| {
        let mut handles = Vec::new();
        for _ in 0..2 {
            let registry = Arc::clone(&registry);
            let barrier = Arc::clone(&barrier);
            handles.push(scope.spawn(move || {
                barrier.wait();
                registry.execute_or_wait("failed-build", || {
                    thread::sleep(Duration::from_millis(50));
                    Err(SharedBuildTerminalFailure::Backend)
                })
            }));
        }
        barrier.wait();
        handles
            .into_iter()
            .map(|handle| handle.join().expect("build thread joins"))
            .collect::<Vec<_>>()
    });

    assert!(
        failures
            .iter()
            .all(|result| *result == Err(SharedBuildTerminalFailure::Backend))
    );
    assert_eq!(registry.active_build_count(), 0);
    assert!(
        registry
            .execute_or_wait("failed-build", successful_result)
            .is_ok()
    );
}

#[test]
fn explicit_leader_and_follower_share_terminal_result() {
    let registry = SharedBuildRegistry::new();

    let leader = match registry.acquire("shared-build") {
        SharedBuildAccess::Leader(leader) => leader,
        SharedBuildAccess::Follower(_) => panic!("first acquisition must lead"),
    };
    let follower = match registry.acquire("shared-build") {
        SharedBuildAccess::Follower(follower) => follower,
        SharedBuildAccess::Leader(_) => panic!("second acquisition must follow"),
    };

    assert_eq!(registry.active_build_count(), 1);
    assert_eq!(registry.waiting_follower_count(), 0);
    let expected = successful_result().expect("result constructs");
    assert_eq!(leader.complete(Ok(expected.clone())), Ok(expected.clone()));

    assert_eq!(follower.wait(), Ok(expected));
    assert_eq!(registry.active_build_count(), 0);
}

#[test]
fn follower_wait_is_bounded_without_cancelling_the_leader() {
    let registry = SharedBuildRegistry::new();

    let leader = match registry.acquire("slow-build") {
        SharedBuildAccess::Leader(leader) => leader,
        SharedBuildAccess::Follower(_) => panic!("first acquisition must lead"),
    };
    let follower = match registry.acquire("slow-build") {
        SharedBuildAccess::Follower(follower) => follower,
        SharedBuildAccess::Leader(_) => panic!("second acquisition must follow"),
    };

    let waiter_started = Arc::new(Barrier::new(2));
    let waiter_release = Arc::new(Barrier::new(2));
    thread::scope(|scope| {
        let child_started = Arc::clone(&waiter_started);
        let child_release = Arc::clone(&waiter_release);
        let waiter = scope.spawn(move || {
            child_started.wait();
            let result = follower.wait_timeout(Duration::from_millis(50));
            child_release.wait();
            result
        });
        waiter_started.wait();
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while registry.waiting_follower_count() != 1 {
            assert!(
                std::time::Instant::now() < deadline,
                "follower did not begin waiting"
            );
            thread::yield_now();
        }
        assert_eq!(registry.active_build_count(), 1);
        assert_eq!(registry.waiting_follower_count(), 1);
        waiter_release.wait();
        assert_eq!(waiter.join().expect("waiter joins"), None);
    });
    assert_eq!(registry.waiting_follower_count(), 0);
    assert_eq!(registry.active_build_count(), 1);
    leader
        .complete(successful_result())
        .expect("leader still completes");
    assert_eq!(registry.active_build_count(), 0);
}

#[test]
fn dropped_leader_fails_followers_and_releases_build_key() {
    let registry = SharedBuildRegistry::new();

    let leader = match registry.acquire("abandoned-build") {
        SharedBuildAccess::Leader(leader) => leader,
        SharedBuildAccess::Follower(_) => panic!("first acquisition must lead"),
    };
    let follower = match registry.acquire("abandoned-build") {
        SharedBuildAccess::Follower(follower) => follower,
        SharedBuildAccess::Leader(_) => panic!("second acquisition must follow"),
    };

    drop(leader);

    assert_eq!(follower.wait(), Err(SharedBuildTerminalFailure::Internal));
    assert!(matches!(
        registry.acquire("abandoned-build"),
        SharedBuildAccess::Leader(_)
    ));
}

#[test]
fn live_logs_reach_each_attached_session_in_order() {
    let registry = SharedBuildRegistry::new();
    let leader = match registry.acquire("logged-build") {
        SharedBuildAccess::Leader(leader) => leader,
        SharedBuildAccess::Follower(_) => panic!("first acquisition must lead"),
    };
    let follower = match registry.acquire("logged-build") {
        SharedBuildAccess::Follower(follower) => follower,
        SharedBuildAccess::Leader(_) => panic!("second acquisition must follow"),
    };
    let mut leader_logs = leader.subscribe_logs(64);
    let mut follower_logs = follower.subscribe_logs(64);

    assert_eq!(registry.publish_log("logged-build", b"first"), 2);
    assert_eq!(registry.publish_log("logged-build", b"second"), 2);

    assert_eq!(
        leader_logs.drain(),
        vec![b"first".to_vec(), b"second".to_vec()]
    );
    assert_eq!(
        follower_logs.drain(),
        vec![b"first".to_vec(), b"second".to_vec()]
    );
}

#[test]
fn follower_wait_forwards_logs_before_terminal_result() {
    let registry = Arc::new(SharedBuildRegistry::new());
    let leader = match registry.acquire("waiting-logs") {
        SharedBuildAccess::Leader(leader) => leader,
        SharedBuildAccess::Follower(_) => panic!("first acquisition must lead"),
    };
    let follower = match registry.acquire("waiting-logs") {
        SharedBuildAccess::Follower(follower) => follower,
        SharedBuildAccess::Leader(_) => panic!("second acquisition must follow"),
    };
    let mut logs = follower.subscribe_logs(64);
    let mut forwarded = Vec::new();
    thread::scope(|scope| {
        let publisher = Arc::clone(&registry);
        let worker = scope.spawn(move || {
            publisher.publish_log("waiting-logs", b"live");
            leader.complete(successful_result())
        });
        let mut forward = |chunk: &[u8]| -> std::io::Result<()> {
            forwarded.extend_from_slice(chunk);
            Ok(())
        };

        let result = follower
            .wait_timeout_with_logs(Duration::from_secs(1), &mut logs, &mut forward)
            .expect("wait succeeds")
            .expect("wait completes");

        assert!(result.is_ok());
        worker
            .join()
            .expect("worker joins")
            .expect("leader succeeds");
    });
    assert_eq!(forwarded, b"live");
}

#[test]
fn slow_session_drops_oldest_logs_and_receives_truncation_marker() {
    let registry = SharedBuildRegistry::new();
    let leader = match registry.acquire("bounded-logs") {
        SharedBuildAccess::Leader(leader) => leader,
        SharedBuildAccess::Follower(_) => panic!("first acquisition must lead"),
    };
    let mut logs = leader.subscribe_logs(8);

    assert_eq!(registry.publish_log("bounded-logs", b"first"), 1);
    assert_eq!(registry.publish_log("bounded-logs", b"second"), 1);

    assert_eq!(
        logs.drain(),
        vec![
            telchar::shared_build::LIVE_LOG_TRUNCATION_MARKER.to_vec(),
            b"second".to_vec(),
        ]
    );
}

#[test]
fn detached_log_session_does_not_prevent_build_completion() {
    let registry = SharedBuildRegistry::new();
    let leader = match registry.acquire("detached-logs") {
        SharedBuildAccess::Leader(leader) => leader,
        SharedBuildAccess::Follower(_) => panic!("first acquisition must lead"),
    };
    let logs = leader.subscribe_logs(8);
    drop(logs);

    assert_eq!(registry.publish_log("detached-logs", b"ignored"), 0);

    leader
        .complete(successful_result())
        .expect("build completes after log receiver detaches");
    assert_eq!(registry.active_build_count(), 0);
}

#[test]
fn distinct_builds_execute_independently() {
    let registry = SharedBuildRegistry::new();
    let executions = AtomicUsize::new(0);

    registry
        .execute_or_wait("build-a", || {
            executions.fetch_add(1, Ordering::SeqCst);
            successful_result()
        })
        .expect("first build succeeds");
    registry
        .execute_or_wait("build-b", || {
            executions.fetch_add(1, Ordering::SeqCst);
            successful_result()
        })
        .expect("second build succeeds");

    assert_eq!(executions.load(Ordering::SeqCst), 2);
}

#[test]
fn worker_output_metadata_is_exact_attempt_scoped_and_does_not_complete_followers() {
    let registry = SharedBuildRegistry::new();
    let SharedBuildAccess::Leader(leader) = registry.acquire("parent") else {
        panic!("leader")
    };
    let SharedBuildAccess::Follower(follower) = registry.acquire("parent") else {
        panic!("follower")
    };
    let output = telchar::store::closure::ClosurePath {
        store_path: "/nix/store/11111111111111111111111111111111-shared".to_owned(),
        nar_hash: "0".repeat(64),
        nar_size: 1,
        references: Vec::new(),
        deriver: None,
        content_address: None,
    };
    registry
        .record_worker_outputs("parent", 7, vec![output.clone()])
        .unwrap();
    assert_eq!(
        registry.worker_outputs("parent", 7).unwrap().as_slice(),
        &[output]
    );
    assert!(registry.worker_outputs("parent", 8).is_none());
    assert!(follower.wait_timeout(Duration::from_millis(1)).is_none());
    leader.complete(successful_result()).unwrap();
    assert!(registry.worker_outputs("parent", 7).is_none());
}

fn successful_result() -> Result<BuildResult, SharedBuildTerminalFailure> {
    BuildResult::new(
        BuildStatus::Built,
        vec![(
            b"out".to_vec(),
            b"/nix/store/11111111111111111111111111111111-shared".to_vec(),
        )],
        OutputTrust::TrustedExecutor,
    )
    .map_err(|_| SharedBuildTerminalFailure::Internal)
}

#[test]
fn ordinary_nix_failure_and_final_logs_survive_a_new_attempt() {
    let registry = SharedBuildRegistry::new();
    let SharedBuildAccess::Leader(leader) = registry.acquire("ordinary-failure") else {
        panic!("leader");
    };
    let SharedBuildAccess::Follower(follower) = registry.acquire("ordinary-failure") else {
        panic!("follower");
    };
    let mut logs = follower.subscribe_logs(1024);
    registry.publish_log("ordinary-failure", b"builder log\n");
    let result = BuildResult::failed(telchar::backend::BuildFailure {
        status: 3,
        message: "builder failed with exit code 3".to_owned(),
    })
    .unwrap();
    leader.complete(Ok(result.clone())).unwrap();
    // A retry starts before the old follower reads. It must not steal its result.
    let SharedBuildAccess::Leader(retry) = registry.acquire("ordinary-failure") else {
        panic!("retry leads");
    };
    let mut received = Vec::new();
    let terminal = follower
        .wait_timeout_with_logs(Duration::from_secs(1), &mut logs, |chunk| {
            received.extend_from_slice(chunk);
            Ok(())
        })
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(terminal, result);
    assert_eq!(received, b"builder log\n");
    assert_eq!(registry.active_build_count(), 1);
    drop(retry);
    assert_eq!(registry.active_build_count(), 0);
}
