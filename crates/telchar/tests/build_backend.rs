//! Tests build backend contracts and failure boundaries, including routing selects first backend with matching system and features.

use std::io;
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use nix_worker_protocol::{ProtocolSessionLimits, WorkerReader};
use telchar::backend::{
    BackendCapabilities, BackendKind, BackendPool, BackendTarget, BuildBackend, BuildExecution,
    BuildResult, BuildStatus, CancellationCapability, ExecutionRecovery, LogRecovery, OutputTrust,
    select_backend,
};
use telchar::build::BuildRequest;

#[test]
fn routing_selects_highest_priority_backend_with_matching_system_and_features() {
    let backends = [
        BackendTarget::new("local", BackendKind::Local, "x86_64-linux", ["kvm"])
            .expect("local backend is valid"),
        BackendTarget::new(
            "ssh-fast",
            BackendKind::StaticSsh,
            "x86_64-linux",
            ["big-parallel", "kvm"],
        )
        .and_then(|target| target.with_selection_priority(10))
        .expect("SSH backend is valid"),
        BackendTarget::new(
            "nomad-fallback",
            BackendKind::Nomad,
            "x86_64-linux",
            ["big-parallel", "kvm"],
        )
        .expect("Nomad backend is valid"),
    ];

    assert_eq!(
        select_backend(&backends, "x86_64-linux", &["kvm"])
            .expect("compatible backend exists")
            .name(),
        "ssh-fast"
    );
    assert_eq!(
        select_backend(&backends, "x86_64-linux", &["big-parallel", "kvm"])
            .expect("compatible backend exists")
            .name(),
        "ssh-fast"
    );
    assert!(select_backend(&backends, "aarch64-linux", &[]).is_none());
    assert!(select_backend(&backends, "x86_64-linux", &["benchmark"]).is_none());
}

#[test]
fn builtin_routing_preserves_features_priority_and_capacity() {
    let targets = vec![
        BackendTarget::new("nomad-amd64", BackendKind::Nomad, "x86_64-linux", ["kvm"])
            .unwrap()
            .with_selection_priority(10)
            .unwrap(),
        BackendTarget::new("nomad-arm64", BackendKind::Nomad, "aarch64-linux", ["kvm"]).unwrap(),
        BackendTarget::new(
            "reserved",
            BackendKind::Nomad,
            "aarch64-linux",
            ["kvm", "benchmark"],
        )
        .unwrap()
        .with_mandatory_features(["benchmark"])
        .unwrap()
        .with_selection_priority(100)
        .unwrap(),
    ];
    assert_eq!(
        select_backend(&targets, "builtin", &["kvm"])
            .unwrap()
            .name(),
        "nomad-amd64"
    );
    assert_eq!(
        select_backend(&targets, "builtin", &["benchmark"])
            .unwrap()
            .name(),
        "reserved"
    );
    assert!(select_backend(&targets, "builtin", &["missing"]).is_none());
    let pool = BackendPool::new(targets, vec![1, 1, 1]).unwrap();
    let first = pool
        .acquire("builtin", &["kvm"], Duration::from_secs(1))
        .unwrap();
    let second = pool
        .acquire("builtin", &["kvm"], Duration::from_secs(1))
        .unwrap();
    assert_eq!(first.target().system(), "x86_64-linux");
    assert_eq!(second.target().system(), "aarch64-linux");
    assert_eq!(
        pool.acquire("builtin", &["kvm"], Duration::from_millis(1))
            .unwrap_err()
            .kind(),
        io::ErrorKind::TimedOut
    );
}

#[test]
fn backend_pool_falls_back_to_available_capacity_by_priority() {
    let pool = BackendPool::new(
        vec![
            BackendTarget::new("local", BackendKind::Local, "x86_64-linux", ["kvm"])
                .expect("local backend is valid"),
            BackendTarget::new(
                "ssh",
                BackendKind::StaticSsh,
                "x86_64-linux",
                ["kvm", "big-parallel"],
            )
            .and_then(|target| target.with_selection_priority(10))
            .expect("SSH backend is valid"),
        ],
        vec![1, 1],
    )
    .expect("backend pool is valid");
    let held = pool
        .acquire("x86_64-linux", &["kvm"], Duration::from_secs(1))
        .expect("first local permit acquires");
    assert_eq!(held.target().name(), "ssh");

    let waiting_pool = pool.clone();
    let started = Arc::new(Barrier::new(2));
    let waiting_started = Arc::clone(&started);
    let waiter = thread::spawn(move || {
        waiting_started.wait();
        waiting_pool
            .acquire("x86_64-linux", &["kvm"], Duration::from_secs(1))
            .expect("fallback permit acquires")
            .target()
            .name()
            .to_owned()
    });
    started.wait();
    assert_eq!(waiter.join().expect("waiter joins"), "local");
    drop(held);

    let ssh = pool
        .acquire(
            "x86_64-linux",
            &["big-parallel", "kvm"],
            Duration::from_secs(1),
        )
        .expect("feature-specific SSH permit acquires");
    assert_eq!(ssh.target().name(), "ssh");
}

#[test]
fn backend_pool_rejects_ambiguous_capacity_identity() {
    let result = BackendPool::new(
        vec![
            BackendTarget::new(
                "shared",
                BackendKind::Local,
                "x86_64-linux",
                [] as [&str; 0],
            )
            .unwrap(),
            BackendTarget::new(
                "shared",
                BackendKind::Nomad,
                "aarch64-linux",
                [] as [&str; 0],
            )
            .unwrap(),
        ],
        vec![1, 10],
    );
    assert_eq!(
        result.err().expect("ambiguous identity rejected").kind(),
        io::ErrorKind::InvalidInput
    );
}

#[test]
fn backend_pool_preserves_order_for_equal_priorities() {
    let pool = BackendPool::new(
        vec![
            BackendTarget::new("first", BackendKind::Local, "x86_64-linux", ["kvm"])
                .expect("first backend is valid"),
            BackendTarget::new("second", BackendKind::Nomad, "x86_64-linux", ["kvm"])
                .expect("second backend is valid"),
        ],
        vec![1, 1],
    )
    .expect("backend pool is valid");

    let permit = pool
        .acquire("x86_64-linux", &["kvm"], Duration::from_secs(1))
        .expect("permit acquires");

    assert_eq!(permit.target().name(), "first");
}

#[test]
fn backend_locality_ranks_only_available_capacity_within_priority() {
    let targets = vec![
        BackendTarget::new("ssh", BackendKind::StaticSsh, "x86_64-linux", ["kvm"]).unwrap(),
        BackendTarget::new("nomad", BackendKind::Nomad, "x86_64-linux", ["kvm"]).unwrap(),
        BackendTarget::new("priority", BackendKind::Local, "x86_64-linux", ["kvm"])
            .unwrap()
            .with_selection_priority(10)
            .unwrap(),
    ];
    let pool = BackendPool::new(targets, vec![1, 1, 1]).unwrap();
    let acquire = |ready: &str| {
        pool.acquire_ranked_where(
            "x86_64-linux",
            &["kvm"],
            Duration::from_millis(1),
            |target| ready != target.name(),
            |target| {
                if target.name() == "nomad" {
                    u64::MAX
                } else {
                    0
                }
            },
        )
        .unwrap()
    };
    let priority = acquire("");
    assert_eq!(priority.target().name(), "priority");
    let producer = acquire("");
    assert_eq!(producer.target().name(), "nomad");
    let fallback = acquire("");
    assert_eq!(fallback.target().name(), "ssh");
    drop((producer, fallback));
    let unavailable = acquire("nomad");
    assert_eq!(unavailable.target().name(), "ssh");
    drop(unavailable);
    let stale = pool
        .acquire_ranked_where(
            "x86_64-linux",
            &["kvm"],
            Duration::from_millis(1),
            |_| true,
            |target| u64::from(target.name() == "removed-producer"),
        )
        .unwrap();
    assert_eq!(stale.target().name(), "ssh");
    assert_eq!(priority.target().name(), "priority");
}

#[test]
fn backend_pool_skips_unavailable_compatible_targets() {
    let pool = BackendPool::new(
        vec![
            BackendTarget::new(
                "ssh-offline",
                BackendKind::StaticSsh,
                "x86_64-linux",
                ["kvm"],
            )
            .expect("offline backend is valid"),
            BackendTarget::new("ssh-ready", BackendKind::StaticSsh, "x86_64-linux", ["kvm"])
                .expect("ready backend is valid"),
        ],
        vec![1, 1],
    )
    .expect("backend pool is valid");

    let permit = pool
        .acquire_where("x86_64-linux", &["kvm"], Duration::from_secs(1), |target| {
            target.name() == "ssh-ready"
        })
        .expect("ready backend acquires");
    assert_eq!(permit.target().name(), "ssh-ready");
    drop(permit);
    assert_eq!(
        pool.acquire_where("x86_64-linux", &["kvm"], Duration::from_secs(1), |_| false,)
            .expect_err("unavailable fleet rejects before capacity wait")
            .kind(),
        io::ErrorKind::NotConnected
    );
}

#[test]
fn backend_pool_times_out_and_releases_after_failure_paths() {
    let pool = BackendPool::new(
        vec![
            BackendTarget::new("ssh", BackendKind::StaticSsh, "x86_64-linux", ["kvm"])
                .expect("SSH backend is valid"),
        ],
        vec![1],
    )
    .expect("backend pool is valid");
    let held = pool
        .acquire("x86_64-linux", &["kvm"], Duration::from_secs(1))
        .expect("first permit acquires");
    let started = Instant::now();
    let error = pool
        .acquire("x86_64-linux", &["kvm"], Duration::from_millis(25))
        .expect_err("busy backend times out");
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert!(started.elapsed() >= Duration::from_millis(20));
    drop(held);
    assert!(
        pool.acquire("x86_64-linux", &["kvm"], Duration::from_millis(25))
            .is_ok()
    );
    assert_eq!(
        pool.acquire("aarch64-linux", &[], Duration::from_millis(25))
            .expect_err("incompatible backend is unavailable")
            .kind(),
        io::ErrorKind::Unsupported
    );
}

#[test]
fn backend_kinds_advertise_coordination_capabilities() {
    let output_only = BackendCapabilities::new(
        ExecutionRecovery::OutputOnly,
        CancellationCapability::ConnectionBound,
        LogRecovery::LiveOnly,
    );
    let adoptable = BackendCapabilities::new(
        ExecutionRecovery::Adoptable,
        CancellationCapability::Explicit,
        LogRecovery::LiveOnly,
    );

    for kind in [BackendKind::Local, BackendKind::StaticSsh] {
        let target = BackendTarget::new("builder", kind, "x86_64-linux", [] as [&str; 0])
            .expect("backend target is valid");
        assert_eq!(target.capabilities(), output_only);
    }

    let nomad = BackendTarget::new("nomad", BackendKind::Nomad, "x86_64-linux", [] as [&str; 0])
        .expect("Nomad target is valid");
    assert_eq!(nomad.capabilities(), adoptable);
}

#[test]
fn backend_contract_forwards_logs_and_returns_terminal_result() {
    let build = admitted_request();
    let execution = BuildExecution::new("request-1", &build, Duration::from_secs(30))
        .expect("execution is valid");
    let mut backend = FixtureBackend;
    let mut logs = Vec::new();

    let result = backend
        .execute_with_logs(
            &execution,
            &mut |chunk| {
                logs.extend_from_slice(chunk);
                Ok(())
            },
            &mut || Ok(false),
        )
        .expect("backend succeeds");

    assert_eq!(logs, b"building\n");
    assert_eq!(result.status(), BuildStatus::Built);
    assert_eq!(result.output_trust(), OutputTrust::TrustedExecutor);
    assert_eq!(result.outputs(), &[(b"out".to_vec(), output_path())]);
}

struct FixtureBackend;

impl BuildBackend for FixtureBackend {
    fn execute_with_logs(
        &mut self,
        execution: &BuildExecution<'_>,
        logs: &mut dyn FnMut(&[u8]) -> io::Result<()>,
        cancelled: &mut dyn FnMut() -> io::Result<bool>,
    ) -> io::Result<BuildResult> {
        assert_eq!(execution.request_id(), "request-1");
        assert_eq!(execution.timeout(), Duration::from_secs(30));
        assert_eq!(execution.build().system(), "x86_64-linux");
        assert!(!cancelled()?);
        logs(b"building\n")?;
        BuildResult::new(
            BuildStatus::Built,
            vec![(b"out".to_vec(), output_path())],
            OutputTrust::TrustedExecutor,
        )
    }
}

fn admitted_request() -> BuildRequest {
    let output = output_path();
    let mut wire = Vec::new();
    write_string(
        &mut wire,
        b"/nix/store/00000000000000000000000000000000-backend.drv",
    );
    write_integer(&mut wire, 1);
    write_string(&mut wire, b"out");
    write_string(&mut wire, &output);
    write_string(&mut wire, b"");
    write_string(&mut wire, b"");
    write_integer(&mut wire, 0);
    write_string(&mut wire, b"x86_64-linux");
    write_string(&mut wire, b"/bin/sh");
    write_integer(&mut wire, 2);
    write_string(&mut wire, b"-c");
    write_string(&mut wire, b"printf backend > $out");
    write_integer(&mut wire, 4);
    for (key, value) in [
        (b"builder".as_slice(), b"/bin/sh".as_slice()),
        (b"name".as_slice(), b"backend".as_slice()),
        (b"out".as_slice(), output.as_slice()),
        (b"system".as_slice(), b"x86_64-linux".as_slice()),
    ] {
        write_string(&mut wire, key);
        write_string(&mut wire, value);
    }
    write_integer(&mut wire, 0);
    let mut reader = WorkerReader::new(wire.as_slice(), ProtocolSessionLimits::DEFAULT);
    let worker = reader
        .complete_build_derivation()
        .expect("worker request parses");
    let backends = [BackendTarget::new(
        "fixture",
        BackendKind::Local,
        "x86_64-linux",
        [] as [&str; 0],
    )
    .expect("backend parses")];
    BuildRequest::from_worker_request(&worker, &backends).expect("request admits")
}

fn write_integer(output: &mut Vec<u8>, value: u64) {
    output.extend_from_slice(&value.to_le_bytes());
}

fn write_string(output: &mut Vec<u8>, value: &[u8]) {
    write_integer(output, value.len() as u64);
    output.extend_from_slice(value);
    output.extend_from_slice(&[0; 7][..(8 - value.len() % 8) % 8]);
}

fn output_path() -> Vec<u8> {
    b"/nix/store/33333333333333333333333333333333-backend".to_vec()
}

#[test]
fn build_execution_retains_request_completion_counts_when_routed() {
    let build = admitted_request();
    let mut execution = BuildExecution::new("graph-node", &build, Duration::from_secs(30)).unwrap();
    assert!(execution.request_backend_counts().is_empty());
    let counts = std::collections::BTreeMap::from([
        ("backend-a".to_owned(), 2),
        ("backend-b".to_owned(), 1),
    ]);
    execution.set_request_backend_counts(counts.clone());
    execution.set_target_name("backend-a").unwrap();
    assert_eq!(execution.clone().request_backend_counts(), &counts);
}
