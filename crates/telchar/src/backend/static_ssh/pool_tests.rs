use super::*;
use std::os::unix::fs::PermissionsExt;

struct Fixture {
    _root: tempfile::TempDir,
    _nix: crate::fixture::nix::NixFixture,
    config: StaticSshBackendConfig,
    pool: ConnectionPool,
}

impl Fixture {
    fn new() -> Self {
        Self::with_maximum_connections(2)
    }

    fn with_maximum_connections(maximum: usize) -> Self {
        let nix = crate::fixture::nix::NixFixture::create().unwrap();
        let root = tempfile::tempdir().unwrap();
        let identity = root.path().join("identity");
        let hosts = root.path().join("known-hosts");
        let ssh = root.path().join("ssh");
        std::fs::write(&identity, "private key").unwrap();
        std::fs::set_permissions(&identity, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::write(&hosts, "host ssh-ed25519 AAAA\n").unwrap();
        let mut script = String::from("#!/bin/sh\n");
        for (key, value) in nix.environment() {
            script.push_str(&format!(
                "export {key}='{}'\n",
                value.replace('\'', "'\\''")
            ));
        }
        script.push_str("exec nix-daemon --stdio\n");
        std::fs::write(&ssh, script).unwrap();
        std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = root.path().join("service.toml");
        std::fs::write(&path, format!("route_trivial_local = false\n[[backends.ssh]]\nmaximum_connections = {maximum}\nidentity_file = {:?}\nknown_hosts_file = {:?}\nssh_program = {:?}\n[backends.ssh.pool]\nsource = \"static\"\n[backends.ssh.pool.host]\naddress = \"host\"\n", identity, hosts, ssh)).unwrap();
        let config = crate::service::config::ServiceConfig::load_with_environment(&path, |_| None)
            .unwrap()
            .static_ssh_backends()[0]
            .clone();
        Self {
            _root: root,
            _nix: nix,
            config,
            pool: ConnectionPool::new(maximum),
        }
    }

    fn checkout(&self) -> Lease {
        let mut lease = self
            .pool
            .acquire(Instant::now() + Duration::from_secs(5), &mut || Ok(false))
            .unwrap();
        Connection::prepare(
            &mut lease,
            &self.config,
            &Mutex::new(ActiveConnection::default()),
        )
        .unwrap();
        assert!(
            lease
                .connection
                .as_mut()
                .unwrap()
                .remote
                .as_mut()
                .unwrap()
                .query_valid_paths(&[], false)
                .unwrap()
                .is_empty()
        );
        lease
    }
}

fn pid(lease: &Lease) -> u32 {
    lease
        .connection
        .as_ref()
        .unwrap()
        .control
        .child
        .lock()
        .unwrap()
        .id()
}

#[test]
fn sequential_transactions_reuse_authenticated_worker_and_idle_drop_reconnects() {
    let fixture = Fixture::new();
    let lease = fixture.checkout();
    let first = pid(&lease);
    lease.recycle();
    let mut lease = fixture.checkout();
    assert_eq!(
        pid(&lease),
        first,
        "second transaction must keep WorkerClient and SSH child"
    );
    lease
        .connection
        .as_mut()
        .unwrap()
        .control
        .child
        .lock()
        .unwrap()
        .kill_and_reap();
    lease.recycle();
    let lease = fixture.checkout();
    assert_ne!(pid(&lease), first);
}

#[test]
fn active_failure_is_not_retried_and_other_connection_remains_reusable() {
    let fixture = Fixture::new();
    let mut failed = fixture.checkout();
    let healthy = fixture.checkout();
    let healthy_pid = pid(&healthy);
    failed
        .connection
        .as_mut()
        .unwrap()
        .control
        .child
        .lock()
        .unwrap()
        .kill_and_reap();
    assert!(
        failed
            .connection
            .as_mut()
            .unwrap()
            .remote
            .as_mut()
            .unwrap()
            .query_valid_paths(&[], false)
            .is_err()
    );
    drop(failed);
    healthy.recycle();
    let healthy = fixture.checkout();
    assert_eq!(pid(&healthy), healthy_pid);
}

#[test]
fn identity_and_host_key_rotation_replace_idle_sessions_and_unsafe_permissions_reject() {
    let fixture = Fixture::new();
    let lease = fixture.checkout();
    let first = pid(&lease);
    lease.recycle();
    std::fs::write(fixture.config.identity_file(), "rotated private key").unwrap();
    let lease = fixture.checkout();
    assert_ne!(pid(&lease), first);
    let second = pid(&lease);
    lease.recycle();
    std::fs::write(fixture.config.known_hosts_file(), "host ssh-ed25519 BBBB\n").unwrap();
    let lease = fixture.checkout();
    assert_ne!(pid(&lease), second);
    lease.recycle();
    for path in [
        fixture.config.identity_file(),
        fixture.config.known_hosts_file(),
    ] {
        let original = std::fs::metadata(path).unwrap().permissions();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o666)).unwrap();
        let mut lease = fixture
            .pool
            .acquire(Instant::now() + Duration::from_secs(1), &mut || Ok(false))
            .unwrap();
        assert!(
            Connection::prepare(
                &mut lease,
                &fixture.config,
                &Mutex::new(ActiveConnection::default())
            )
            .is_err()
        );
        drop(lease);
        std::fs::set_permissions(path, original).unwrap();
    }
}

#[test]
fn occupied_pool_wait_respects_deadline_and_cancellation() {
    let pool = ConnectionPool::new(1);
    let _held = pool
        .acquire(Instant::now() + Duration::from_secs(1), &mut || Ok(false))
        .unwrap();
    assert_eq!(
        pool.acquire(Instant::now() + Duration::from_millis(20), &mut || Ok(
            false
        ))
        .err()
        .unwrap()
        .kind(),
        io::ErrorKind::TimedOut
    );
    assert_eq!(
        pool.acquire(Instant::now() + Duration::from_secs(10), &mut || Ok(true))
            .err()
            .unwrap()
            .kind(),
        io::ErrorKind::ConnectionAborted
    );
}

mod build_request_support {
    use crate::backend::{BackendKind, BackendTarget};
    use crate::build::BuildRequest;
    use nix_worker_protocol::{ProtocolSessionLimits, WorkerReader};

    pub fn admitted_request() -> BuildRequest {
        let output = b"/nix/store/11111111111111111111111111111111-static-ssh-output";
        let mut wire = Vec::new();
        write_string(
            &mut wire,
            b"/nix/store/00000000000000000000000000000000-static-ssh.drv",
        );
        write_integer(&mut wire, 1);
        write_string(&mut wire, b"out");
        write_string(&mut wire, output);
        write_string(&mut wire, b"");
        write_string(&mut wire, b"");
        write_integer(&mut wire, 0);
        write_string(&mut wire, b"x86_64-linux");
        write_string(&mut wire, b"/bin/sh");
        write_integer(&mut wire, 0);
        write_integer(&mut wire, 4);
        for (key, value) in [
            (b"builder".as_slice(), b"/bin/sh".as_slice()),
            (b"name".as_slice(), b"static-ssh".as_slice()),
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
        output.resize(output.len() + (8 - value.len() % 8) % 8, 0);
    }
}

#[test]
fn rooted_preparation_and_build_share_one_bounded_worker_connection() {
    let fixture = Fixture::with_maximum_connections(1);
    let daemon = fixture
        ._nix
        .start_daemon(crate::fixture::nix::TrustMode::Trusted)
        .unwrap();
    let gateway = GatewayStoreEndpoint::parse(&daemon.store_url()).unwrap();
    let build = build_request_support::admitted_request();
    let mut execution = BuildExecution::new("pool-build", &build, Duration::from_secs(5)).unwrap();
    execution.set_input_closure(Vec::new()).unwrap();
    let receipts = fixture._root.path().join("receipts");
    let drop_marker = fixture._root.path().join("drop");
    let peer = fixture._root.path().join("worker.py");
    std::fs::write(&peer, include_str!("../../../tests/fixtures/ssh_worker.py")).unwrap();
    std::fs::write(fixture.config.ssh_program(), format!("#!/bin/sh\nexport SSH_TEST_RECEIPTS={receipts:?}\nexport SSH_TEST_DROP={drop_marker:?}\nexec python3 {peer:?}\n")).unwrap();
    let live_workers = fixture._root.path().join("live-workers");
    let script = std::fs::read_to_string(fixture.config.ssh_program()).unwrap();
    std::fs::write(
        fixture.config.ssh_program(),
        script.replace(
            "exec python3",
            &format!("export SSH_TEST_LIVE_WORKERS={live_workers:?}\nexec python3"),
        ),
    )
    .unwrap();
    let mut previous_build = None;
    for _ in 0..2 {
        let mut backend = StaticSshBackend::with_connections(
            fixture.config.clone(),
            gateway.clone(),
            crate::service::transfer_limits::ObjectAdmissionState::new(&Default::default()),
            fixture.pool.clone(),
        );
        let result = backend
            .execute_with_logs(&execution, &mut |_| Ok(()), &mut || Ok(false))
            .unwrap();
        assert!(
            result.failure().is_some(),
            "ordinary build failure keeps worker protocol synchronized"
        );
        let state = fixture.pool.inner.lock().unwrap();
        assert_eq!(state.idle.len(), 1);
        let child = state.idle[0].control.child.lock().unwrap().id();
        assert!(
            std::fs::read_to_string(live_workers.with_extension("counts"))
                .unwrap()
                .lines()
                .all(|count| count == "1"),
            "maximum_connections=1 must bound simultaneous live workers"
        );
        if let Some(previous) = previous_build.replace(child) {
            assert_eq!(
                previous, child,
                "rooted connection is reused after resetting preparation options"
            );
        }
    }
    assert_eq!(
        std::fs::read_to_string(&receipts).unwrap(),
        "connect\nbuild\nbuild\n"
    );
    assert_eq!(
        std::fs::read_to_string(live_workers.with_extension("counts")).unwrap(),
        "1\n1\n",
        "maximum_connections=1 bounds actual live workers, not only pool slots"
    );
    std::fs::write(&drop_marker, "drop after receiving BuildDerivation").unwrap();
    let mut backend = StaticSshBackend::with_connections(
        fixture.config.clone(),
        gateway,
        crate::service::transfer_limits::ObjectAdmissionState::new(&Default::default()),
        fixture.pool.clone(),
    );
    assert!(
        backend
            .execute_with_logs(&execution, &mut |_| Ok(()), &mut || Ok(false))
            .is_err()
    );
    assert_eq!(
        std::fs::read_to_string(&receipts).unwrap(),
        "connect\nbuild\nbuild\nbuild\n",
        "active drop must not reconnect or resend BuildDerivation"
    );
    assert_eq!(fixture.pool.inner.lock().unwrap().occupied, 0);
}

#[test]
fn pooled_transport_keeps_explicit_identity_and_strict_host_key_policy() {
    let fixture = Fixture::new();
    let command = ssh_command(&fixture.config);
    let arguments = command
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    for option in [
        "BatchMode=yes",
        "StrictHostKeyChecking=yes",
        "IdentitiesOnly=yes",
        "ClearAllForwardings=yes",
        "ControlMaster=no",
        "ControlPath=none",
    ] {
        assert!(arguments.windows(2).any(|pair| pair == ["-o", option]));
    }
    assert!(
        arguments
            .windows(2)
            .any(|pair| pair == ["-i", fixture.config.identity_file().to_str().unwrap()])
    );
    assert!(arguments.contains(&format!(
        "UserKnownHostsFile={}",
        fixture.config.known_hosts_file().display()
    )));
    assert_eq!(arguments[arguments.len() - 2], fixture.config.destination());
    assert_eq!(arguments.last().unwrap(), "nix-daemon --stdio");
}
