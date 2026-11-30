//! Exercises production input selection across a subprocess worker-protocol boundary.
use super::*;
use std::os::unix::fs::PermissionsExt;

fn select(mode: &str, substituters: bool) {
    let root = tempfile::tempdir().unwrap();
    let identity = root.path().join("identity");
    let hosts = root.path().join("hosts");
    let ssh = root.path().join("ssh");
    std::fs::write(&identity, "key").unwrap();
    std::fs::set_permissions(&identity, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::write(&hosts, "host ssh-ed25519 AAAA\n").unwrap();
    let script = include_str!("../../../tests/fixtures/input_source_worker.py")
        .replace("FIXTURE_ROOT", &root.path().display().to_string())
        .replace("FIXTURE_MODE", mode);
    std::fs::write(&ssh, script).unwrap();
    std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = root.path().join("service.toml");
    std::fs::write(&path, format!("route_trivial_local = false\n\n[[backends.ssh]]\nidentity_file = {identity:?}\nknown_hosts_file = {hosts:?}\nssh_program = {ssh:?}\ninput_substitution_timeout_seconds = 1\n{}[backends.ssh.pool]\nsource = \"static\"\n[backends.ssh.pool.host]\naddress = \"host\"\n", if substituters { "input_source = \"substituters\"\n" } else { "" })).unwrap();
    let config = crate::service::config::ServiceConfig::load_with_environment(&path, |_| None)
        .unwrap()
        .static_ssh_backends()[0]
        .clone();
    let pool = ConnectionPool::new(1);
    let active = std::sync::Mutex::new(pool::ActiveConnection::default());
    let mut lease = pool
        .acquire(Instant::now() + Duration::from_secs(5), &mut || Ok(false))
        .unwrap();
    pool::Connection::prepare(&mut lease, &config, &active).unwrap();
    let closure = (0..3)
        .map(|i| crate::store::closure::ClosurePath {
            store_path: format!("/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-input-{i}"),
            nar_hash: "0".repeat(64),
            nar_size: 10,
            references: vec![],
            deriver: None,
            content_address: None,
        })
        .collect::<Vec<_>>();
    let inputs = select_remote_inputs(&mut lease, &config, &active, &closure).unwrap();
    let expected = if substituters && mode != "miss" {
        vec![closure[2].clone()]
    } else {
        closure[1..].to_vec()
    };
    assert_eq!(inputs, expected);
    // Fallback must leave a usable connection, not a timed-out or desynchronized one.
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
    drop(lease);
    let calls = std::fs::read_to_string(root.path().join("calls")).unwrap();
    assert_eq!(
        calls.matches("substitute").count(),
        usize::from(substituters)
    );
    assert_eq!(
        calls.matches("connect").count(),
        if substituters && matches!(mode, "error" | "timeout") {
            2
        } else {
            1
        }
    );
}

#[test]
fn static_ssh_gateway_default_never_substitutes() {
    select("hit", false);
}
#[test]
fn static_ssh_substitution_hits_only_upload_misses() {
    select("hit", true);
}
#[test]
fn static_ssh_cache_misses_use_gateway() {
    select("miss", true);
}
#[test]
fn static_ssh_substitution_error_reconnects_before_gateway_fallback() {
    select("error", true);
}
#[test]
fn static_ssh_substitution_deadline_kills_and_reaps_before_gateway_fallback() {
    select("timeout", true);
}
