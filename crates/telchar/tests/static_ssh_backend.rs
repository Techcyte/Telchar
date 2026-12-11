//! Tests static ssh backend contracts and failure boundaries, including load config.

use std::fmt;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tracing::field::{Field, Visit};
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::prelude::*;

use telchar::backend::static_ssh::{StaticSshBackend, StaticSshHealth, StaticSshHealthState};
use telchar::backend::{BuildBackend, BuildExecution};
use telchar::service::config::ServiceConfig;
use telchar::store::daemon::{GatewayStoreConnection, GatewayStoreEndpoint};

#[path = "support/build_request.rs"]
mod build_request_support;

use build_request_support::admitted_request;

#[path = "support/signed_input.rs"]
mod signed_input;

#[test]
fn static_ssh_preserves_fresh_input_signatures() {
    let name = "static_ssh_preserves_fresh_input_signatures";
    let uri = std::env::var("TELCHAR_WORKER_TEST_STORE_URI").or_else(|error| {
        if std::env::var_os("TELCHAR_STORE_ROOT").is_some() {
            Ok("unix:///nix/var/nix/daemon-socket/socket".to_owned())
        } else {
            Err(error)
        }
    });
    let Ok(uri) = uri else {
        let status = std::process::Command::new("bash")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../tests/worker-store.sh"
            ))
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .status()
            .unwrap();
        assert!(status.success());
        return;
    };
    let root = tempfile::tempdir().unwrap();
    let endpoint = GatewayStoreEndpoint::parse(&uri).unwrap();
    let input = signed_input::add_input(&endpoint, root.path());
    let mut closure = telchar::store::closure::GatewayStoreClosureBackend::new(endpoint.clone());
    let retained = telchar::store::closure::StoreClosureBackend::input_closure(
        &mut closure,
        &[input.as_bytes().to_vec()],
    )
    .unwrap();
    // Sign after admission: retained closure metadata must not freeze signatures.
    let keys = signed_input::sign_input(&endpoint, root.path(), &input);
    let worker_socket = root.path().join("worker.sock");
    let identity = root.path().join("identity");
    let hosts = root.path().join("hosts");
    let ssh = root.path().join("ssh");
    let diagnostics = root.path().join("ssh.log");
    fs::write(&identity, "fixture-key").unwrap();
    fs::set_permissions(&identity, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(&hosts, "fixture ssh-ed25519 AAAA\n").unwrap();
    fs::write(&ssh, format!(
        "#!/bin/sh\nexec bash '{}/../../tests/worker-store.sh' /bin/sh -c 'ln -s \"$NIX_DAEMON_SOCKET_PATH\" \"$1\"; exec nix-daemon --stdio' fixture '{}' 2>'{}'\n",
        env!("CARGO_MANIFEST_DIR"), worker_socket.display(), diagnostics.display(),
    )).unwrap();
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o755)).unwrap();
    let config_path = root.path().join("service.toml");
    fs::write(&config_path, format!(
        "route_trivial_local = false\n[[backends.ssh]]\nidentity_file = {identity:?}\nknown_hosts_file = {hosts:?}\nssh_program = {ssh:?}\n[backends.ssh.pool]\nsource = \"static\"\n[backends.ssh.pool.host]\naddress = \"fixture\"\n",
    )).unwrap();
    let config = load_config(&config_path, std::convert::identity);
    let mut backend = StaticSshBackend::new(
        config.static_ssh_backends()[0].clone(),
        endpoint.clone(),
        telchar::service::transfer_limits::ObjectAdmissionState::new(&Default::default()),
    );
    let output = "/nix/store/22222222222222222222222222222222-signed-transfer-output";
    let derivation = format!(
        r#"Derive([("out","{output}","","")],[],["{input}"],"x86_64-linux","/bin/sh",["-c","printf built > $out"],[("out","{output}"),("system","x86_64-linux"),("builder","/bin/sh"),("name","signed-transfer")])"#
    );
    let request = telchar::build::BuildRequest::from_stored_derivation(
        b"/nix/store/33333333333333333333333333333333-signed-transfer.drv",
        derivation.as_bytes(),
        &[config.static_ssh_backends()[0].target().clone()],
    )
    .unwrap();
    let mut execution =
        BuildExecution::new("signed-input", &request, Duration::from_secs(60)).unwrap();
    execution.set_input_closure(retained).unwrap();
    backend.execute(&execution).unwrap_or_else(|error| {
        panic!(
            "{error}: {}",
            fs::read_to_string(&diagnostics).unwrap_or_default()
        )
    });
    let remote_uri = format!("unix://{}", worker_socket.display());
    let remote = GatewayStoreEndpoint::parse(&remote_uri).unwrap();
    let before = telchar::store::daemon::GatewayStoreConnection::connect(&endpoint)
        .unwrap()
        .query_path_info(input.as_bytes())
        .unwrap()
        .unwrap();
    let after = telchar::store::daemon::GatewayStoreConnection::connect(&remote)
        .unwrap()
        .query_path_info(input.as_bytes())
        .unwrap()
        .unwrap();
    assert_eq!(after.signatures(), before.signatures());
    assert_eq!(after.signatures().len(), 2);
    signed_input::verify_input(&remote_uri, &input, &keys);
}

#[derive(Clone, Default)]
struct EventCapture(Arc<Mutex<Vec<(tracing::Level, String)>>>);

impl<S> Layer<S> for EventCapture
where
    S: tracing::Subscriber,
{
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        let mut fields = EventFields::default();
        event.record(&mut fields);
        self.0
            .lock()
            .expect("events lock")
            .push((*event.metadata().level(), fields.0));
    }
}

#[derive(Default)]
struct EventFields(String);

impl Visit for EventFields {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if !self.0.is_empty() {
            self.0.push(' ');
        }
        self.0.push_str(field.name());
        self.0.push('=');
        self.0.push_str(&format!("{value:?}"));
    }
}

fn load_config<T>(path: &Path, select: impl FnOnce(ServiceConfig) -> T) -> T {
    select(ServiceConfig::load_with_environment(path, |_| None).expect("configuration loads"))
}

#[test]
fn static_ssh_executor_implements_backend_contract_with_configured_transport() {
    fn assert_backend<T: BuildBackend>() {}
    assert_backend::<StaticSshBackend>();

    let root = std::env::temp_dir().join(format!(
        "telchar-static-ssh-backend-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock is after epoch")
            .as_nanos()
    ));
    fs::create_dir_all(&root).expect("fixture root creates");
    let identity = root.join("identity");
    let known_hosts = root.join("known-hosts");
    let ssh = root.join("ssh");
    let config_path = root.join("telchar.toml");
    fs::write(&identity, "private-key").expect("identity writes");
    fs::set_permissions(&identity, fs::Permissions::from_mode(0o600))
        .expect("identity permissions set");
    fs::write(&known_hosts, "builder ssh-ed25519 AAAA\n").expect("known hosts writes");
    fs::write(&ssh, "#!/bin/sh\nexit 1\n").expect("SSH program writes");
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o755))
        .expect("SSH program permissions set");
    fs::write(
        &config_path,
        format!(
            "route_trivial_local = false\n[[backends.ssh]]\nssh_user = \"telchar-builder\"\nidentity_file = \"{}\"\nknown_hosts_file = \"{}\"\nssh_program = \"{}\"\n[backends.ssh.pool]\nsource = \"static\"\n[backends.ssh.pool.builder]\naddress = \"builder\"\n",
            identity.display(),
            known_hosts.display(),
            ssh.display()
        ),
    )
    .expect("configuration writes");
    let config = load_config(&config_path, std::convert::identity);
    let backend = StaticSshBackend::new(
        config.static_ssh_backends()[0].clone(),
        GatewayStoreEndpoint::parse("unix:///run/nix-daemon.sock").expect("endpoint parses"),
        telchar::service::transfer_limits::ObjectAdmissionState::new(&Default::default()),
    );
    let _backend: &dyn BuildBackend = &backend;
    let _execution_type = std::any::TypeId::of::<BuildExecution<'static>>();
    let _timeout = Duration::from_secs(30);

    fs::remove_dir_all(root).expect("fixture removes");
}

#[test]
fn hostile_transport_diagnostics_do_not_expose_credentials_or_destination() {
    let name = "hostile_transport_diagnostics_do_not_expose_credentials_or_destination";
    if !telchar_test_support::process::is_child(name) {
        telchar_test_support::process::assert_success(&mut telchar_test_support::process::command(
            name,
        ));
        return;
    }
    let root = std::env::temp_dir().join(format!(
        "telchar-static-ssh-redaction-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock is after epoch")
            .as_nanos()
    ));
    fs::create_dir_all(&root).expect("fixture root creates");
    let identity = root.join("secret-identity");
    let known_hosts = root.join("known-hosts");
    let ssh = root.join("ssh");
    let config_path = root.join("telchar.toml");
    fs::write(&identity, "private-key").expect("identity writes");
    fs::set_permissions(&identity, fs::Permissions::from_mode(0o600))
        .expect("identity permissions set");
    fs::write(&known_hosts, "builder ssh-ed25519 AAAA\n").expect("known hosts writes");
    fs::write(
        &ssh,
        format!(
            "#!/bin/sh\nprintf '%s\\n' 'authentication failed for {} using {}' >&2\nsleep 0.05\nexit 1\n",
            "telchar-builder@builder",
            identity.display()
        ),
    )
    .expect("SSH program writes");
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o755))
        .expect("SSH program permissions set");
    fs::write(
        &config_path,
        format!(
            "route_trivial_local = false\n[[backends.ssh]]\nssh_user = \"telchar-builder\"\nidentity_file = \"{}\"\nknown_hosts_file = \"{}\"\nssh_program = \"{}\"\n[backends.ssh.pool]\nsource = \"static\"\n[backends.ssh.pool.builder]\naddress = \"builder\"\n",
            identity.display(),
            known_hosts.display(),
            ssh.display()
        ),
    )
    .expect("configuration writes");
    let config = load_config(&config_path, std::convert::identity);
    let mut backend = StaticSshBackend::new(
        config.static_ssh_backends()[0].clone(),
        GatewayStoreEndpoint::parse("unix:///run/nix-daemon.sock").expect("endpoint parses"),
        telchar::service::transfer_limits::ObjectAdmissionState::new(&Default::default()),
    );
    let build = admitted_request();
    let execution = BuildExecution::new("request-1", &build, Duration::from_secs(1))
        .expect("execution is valid");
    let mut logs = Vec::new();

    let captured = EventCapture::default();
    let dispatch = tracing::Dispatch::new(tracing_subscriber::registry().with(captured.clone()));
    tracing::dispatcher::with_default(&dispatch, || {
        backend
            .execute_with_logs(
                &execution,
                &mut |chunk| {
                    logs.extend_from_slice(chunk);
                    Ok(())
                },
                &mut || Ok(false),
            )
            .expect_err("hostile transport fails");
    });

    let events = captured.0.lock().expect("events lock");
    let dispatched = events
        .iter()
        .find(|(_, fields)| fields.contains("event=\"static_ssh.build.dispatched\""))
        .expect("dispatch event exists");
    assert_eq!(dispatched.0, tracing::Level::INFO);
    for field in [
        "derivation_path=/nix/store/00000000000000000000000000000000-static-ssh.drv",
        "backend=\"pool.builder\"",
        "destination=\"telchar-builder@builder\"",
        "system=\"x86_64-linux\"",
        "required_features=[]",
    ] {
        assert!(
            dispatched.1.contains(field),
            "missing {field}: {}",
            dispatched.1
        );
    }
    let completed = events
        .iter()
        .find(|(_, fields)| fields.contains("event=\"static_ssh.build.completed\""))
        .expect("completion event exists");
    assert_eq!(completed.0, tracing::Level::WARN);
    assert!(completed.1.contains("result=\"failed\""));
    assert!(
        completed
            .1
            .contains("destination=\"telchar-builder@builder\"")
    );
    drop(events);

    let logs = String::from_utf8(logs).expect("logs are UTF-8");
    assert_eq!(logs, "static SSH transport diagnostic\n");
    assert!(!logs.contains("telchar-builder@builder"), "{logs}");
    assert!(
        !logs.contains(identity.to_str().expect("identity path is UTF-8")),
        "{logs}"
    );

    fs::remove_dir_all(root).expect("fixture removes");
}

#[test]
fn timeout_terminates_the_static_ssh_process_group() {
    let fixture = BlockingTransportFixture::new("timeout");
    let mut backend = fixture.backend();
    let build = admitted_request();
    let execution = BuildExecution::new("request-timeout", &build, Duration::from_millis(50))
        .expect("execution is valid");

    let error = backend
        .execute_with_logs(&execution, &mut |_| Ok(()), &mut || Ok(false))
        .expect_err("blocked transport times out");

    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    fixture.assert_descendant_stopped();
}

#[test]
fn cancellation_terminates_the_static_ssh_process_group() {
    let fixture = BlockingTransportFixture::new("cancel");
    let mut backend = fixture.backend();
    let build = admitted_request();
    let execution = BuildExecution::new("request-cancel", &build, Duration::from_secs(1))
        .expect("execution is valid");

    let error = backend
        .execute_with_logs(&execution, &mut |_| Ok(()), &mut || {
            Ok(fixture.pid_path.exists())
        })
        .expect_err("cancelled transport stops");

    assert_eq!(error.kind(), std::io::ErrorKind::ConnectionAborted);
    fixture.assert_descendant_stopped();
}

#[test]
fn log_failure_stops_transport_before_joining_protocol_worker() {
    let fixture = BlockingTransportFixture::new("log-failure");
    // Concurrent child creation must not inherit a writable executable descriptor.
    let published = std::process::Command::new("sh")
        .args(["-c", "printf '%s' \"$1\" > \"$2\"", "write-ssh-fixture"])
        .arg("#!/bin/sh\nprintf 'transport diagnostic\\n' >&2\nsleep 3\n")
        .arg(fixture.root.join("ssh"))
        .status()
        .expect("SSH program writer runs");
    assert!(published.success(), "SSH program writes");
    let mut backend = fixture.backend();
    let build = admitted_request();
    let execution = BuildExecution::new("log-failure", &build, Duration::from_secs(10))
        .expect("execution is valid");
    let started = Instant::now();
    let error = backend
        .execute_with_logs(
            &execution,
            &mut |_| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "attachment closed",
                ))
            },
            &mut || Ok(false),
        )
        .expect_err("log failure stops execution");
    assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "protocol worker waited for transport exit"
    );
}

struct BlockingTransportFixture {
    root: std::path::PathBuf,
    config: telchar::service::config::StaticSshBackendConfig,
    pid_path: std::path::PathBuf,
}

impl BlockingTransportFixture {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "telchar-static-ssh-{name}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock is after epoch")
                .as_nanos()
        ));
        fs::create_dir_all(&root).expect("fixture root creates");
        let identity = root.join("identity");
        let known_hosts = root.join("known-hosts");
        let ssh = root.join("ssh");
        let pid_path = root.join("descendant-pid");
        let config_path = root.join("telchar.toml");
        fs::write(&identity, "private-key").expect("identity writes");
        fs::set_permissions(&identity, fs::Permissions::from_mode(0o600))
            .expect("identity permissions set");
        fs::write(&known_hosts, "builder ssh-ed25519 AAAA\n").expect("known hosts writes");
        fs::write(
            &ssh,
            format!(
                "#!/bin/sh\ntrap 'exit 0' TERM INT\nsh -c 'trap \"exit 0\" TERM INT; printf %s $$ > \"{}\"; while :; do sleep 1; done' &\nwait\n",
                pid_path.display()
            ),
        )
        .expect("SSH program writes");
        fs::set_permissions(&ssh, fs::Permissions::from_mode(0o755))
            .expect("SSH program permissions set");
        fs::write(
            &config_path,
            format!(
                "route_trivial_local = false\n[[backends.ssh]]\nssh_user = \"telchar-builder\"\nidentity_file = \"{}\"\nknown_hosts_file = \"{}\"\nssh_program = \"{}\"\n[backends.ssh.pool]\nsource = \"static\"\n[backends.ssh.pool.builder]\naddress = \"builder\"\n",
                identity.display(),
                known_hosts.display(),
                ssh.display()
            ),
        )
        .expect("configuration writes");
        let config = load_config(&config_path, |config| {
            config.static_ssh_backends()[0].clone()
        });
        Self {
            root,
            config,
            pid_path,
        }
    }

    fn backend(&self) -> StaticSshBackend {
        StaticSshBackend::new(
            self.config.clone(),
            GatewayStoreEndpoint::parse("unix:///run/nix-daemon.sock").expect("endpoint parses"),
            telchar::service::transfer_limits::ObjectAdmissionState::new(&Default::default()),
        )
    }

    fn assert_descendant_stopped(&self) {
        let deadline = Instant::now() + Duration::from_secs(1);
        while !self.pid_path.exists() {
            assert!(
                Instant::now() < deadline,
                "transport descendant did not start"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let pid = fs::read_to_string(&self.pid_path).expect("descendant PID reads");
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            let status = std::process::Command::new("kill")
                .args(["-0", pid.trim()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .expect("process liveness query runs");
            if !status.success() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "static SSH descendant remains alive"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for BlockingTransportFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn malformed_worker_protocol_fails_output_recovery_cleanly() {
    let fixture = RecoveryTransportFixture::new("malformed", "printf 'not-worker-protocol'");

    let error = telchar::backend::static_ssh::recover_outputs(
        &fixture.config,
        &GatewayStoreEndpoint::parse("unix:///run/nix-daemon.sock").expect("endpoint parses"),
        &["/nix/store/11111111111111111111111111111111-static-ssh-output".to_owned()],
        Duration::from_secs(1),
        telchar::service::transfer_limits::ObjectAdmissionState::new(&Default::default()),
    )
    .expect_err("malformed worker protocol fails");

    assert_ne!(error.kind(), std::io::ErrorKind::TimedOut);
}

#[test]
fn output_recovery_shares_active_inbound_occupancy() {
    let fixture = RecoveryTransportFixture::new("occupied", "printf 'not-worker-protocol'");
    let limits = telchar::service::transfer_limits::TransferLimits::parse(
        "1024", "1024", "1024", "1", "1", "1", "1",
    )
    .unwrap();
    let admission = telchar::service::transfer_limits::ObjectAdmissionState::new(&limits);
    let permit = admission.admit_inbound().unwrap();
    let error = telchar::backend::static_ssh::recover_outputs(
        &fixture.config,
        &GatewayStoreEndpoint::parse("unix:///run/nix-daemon.sock").unwrap(),
        &["/nix/store/11111111111111111111111111111111-output".to_owned()],
        Duration::from_secs(1),
        admission.clone(),
    )
    .unwrap_err();
    assert_eq!(error.to_string(), "active object count exceeded");
    drop(permit);
    assert!(admission.admit_inbound().is_ok());
}

#[test]
fn missing_exact_remote_output_fails_before_gateway_import() {
    let fixture = RecoveryTransportFixture::new("missing-output", "exec nix-daemon --stdio");
    let missing = format!(
        "/nix/store/11111111111111111111111111111111-telchar-missing-{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock is after epoch")
            .as_nanos()
    );

    let error = telchar::backend::static_ssh::recover_outputs(
        &fixture.config,
        &GatewayStoreEndpoint::parse("unix:///run/nix-daemon.sock").expect("endpoint parses"),
        &[missing],
        Duration::from_secs(5),
        telchar::service::transfer_limits::ObjectAdmissionState::new(&Default::default()),
    )
    .expect_err("missing remote output fails");

    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    assert_eq!(error.to_string(), "remote output is unavailable");
}

struct RecoveryTransportFixture {
    root: std::path::PathBuf,
    config: telchar::service::config::StaticSshBackendConfig,
}

impl RecoveryTransportFixture {
    fn new(name: &str, body: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "telchar-static-ssh-{name}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock is after epoch")
                .as_nanos()
        ));
        fs::create_dir_all(&root).expect("fixture root creates");
        let identity = root.join("identity");
        let known_hosts = root.join("known-hosts");
        let ssh = root.join("ssh");
        let config_path = root.join("telchar.toml");
        fs::write(&identity, "private-key").expect("identity writes");
        fs::set_permissions(&identity, fs::Permissions::from_mode(0o600))
            .expect("identity permissions set");
        fs::write(&known_hosts, "builder ssh-ed25519 AAAA\n").expect("known hosts writes");
        fs::write(&ssh, format!("#!/bin/sh\n{body}\n")).expect("SSH program writes");
        fs::set_permissions(&ssh, fs::Permissions::from_mode(0o755))
            .expect("SSH program permissions set");
        fs::write(
            &config_path,
            format!(
                "route_trivial_local = false\n[[backends.ssh]]\nssh_user = \"telchar-builder\"\nidentity_file = \"{}\"\nknown_hosts_file = \"{}\"\nssh_program = \"{}\"\n[backends.ssh.pool]\nsource = \"static\"\n[backends.ssh.pool.builder]\naddress = \"builder\"\n",
                identity.display(),
                known_hosts.display(),
                ssh.display()
            ),
        )
        .expect("configuration writes");
        let config = load_config(&config_path, |config| {
            config.static_ssh_backends()[0].clone()
        });
        Self { root, config }
    }
}

impl Drop for RecoveryTransportFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn output_recovery_timeout_terminates_the_static_ssh_process_group() {
    let fixture = BlockingTransportFixture::new("recovery-timeout");

    let error = telchar::backend::static_ssh::recover_outputs(
        &fixture.config,
        &GatewayStoreEndpoint::parse("unix:///run/nix-daemon.sock").expect("endpoint parses"),
        &["/nix/store/11111111111111111111111111111111-static-ssh-output".to_owned()],
        Duration::from_millis(50),
        telchar::service::transfer_limits::ObjectAdmissionState::new(&Default::default()),
    )
    .expect_err("blocked recovery times out");

    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    fixture.assert_descendant_stopped();
}

#[test]
fn startup_probe_records_nix_readiness_without_rejecting_degraded_startup() {
    let root = std::env::temp_dir().join(format!(
        "telchar-static-ssh-verification-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock is after epoch")
            .as_nanos()
    ));
    fs::create_dir_all(&root).expect("fixture root creates");
    let identity = root.join("identity");
    let known_hosts = root.join("known-hosts");
    let ssh = root.join("ssh");
    let config_path = root.join("telchar.toml");
    fs::write(&identity, "private-key").expect("identity writes");
    fs::set_permissions(&identity, fs::Permissions::from_mode(0o600))
        .expect("identity permissions set");
    fs::write(&known_hosts, "builder ssh-ed25519 AAAA\n").expect("known hosts writes");
    fs::write(&ssh, "#!/bin/sh\nexec nix-daemon --stdio\n").expect("SSH program writes");
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o755))
        .expect("SSH program permissions set");
    fs::write(
        &config_path,
        format!(
            "route_trivial_local = false\n[[backends.ssh]]\nssh_user = \"telchar-builder\"\nidentity_file = \"{}\"\nknown_hosts_file = \"{}\"\nssh_program = \"{}\"\n[backends.ssh.pool]\nsource = \"static\"\n[backends.ssh.pool.builder]\naddress = \"builder\"\n",
            identity.display(),
            known_hosts.display(),
            ssh.display()
        ),
    )
    .expect("configuration writes");
    let config = load_config(&config_path, std::convert::identity);

    let health = StaticSshHealth::probe_all(config.static_ssh_backends());
    assert_eq!(
        health.state("pool.builder"),
        Some(StaticSshHealthState::Ready)
    );

    fs::write(&ssh, "#!/bin/sh\nexit 1\n").expect("failing SSH program writes");
    let health = StaticSshHealth::probe_all(config.static_ssh_backends());
    assert_eq!(
        health.state("pool.builder"),
        Some(StaticSshHealthState::Unavailable)
    );

    fs::remove_dir_all(root).expect("fixture removes");
}
