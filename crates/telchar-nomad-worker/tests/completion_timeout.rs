//! Connected completion regression: only the Nomad allocation HTTP API is simulated.
//! The worker, authenticated callback, Nix output transfer, retention and completion are real.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use telchar::backend::{BackendKind, BackendTarget};
use telchar::nomad::backend::render_job_for_features_with_trace_context_at_attempt;
use telchar::persistence as db;
use telchar::service::config::ServiceConfig;
use telchar::store::daemon::{GatewayStoreConnection, GatewayStoreEndpoint};

const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/worker-store.sh");
const DRV: &str = "/nix/store/00000000000000000000000000000000-completion-timeout.drv";
const OUTPUT: &str = "/nix/store/00000000000000000000000000000000-completion-timeout";

struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn output_completion_without_retention_lock_contention_succeeds() {
    connected_completion(false);
}

#[test]
fn output_completion_retention_lock_timeout_delivers_terminal_result() {
    connected_completion(true);
}

fn connected_completion(contended: bool) {
    let test = if contended {
        "output_completion_retention_lock_timeout_delivers_terminal_result"
    } else {
        "output_completion_without_retention_lock_contention_succeeds"
    };
    if std::env::var_os("TELCHAR_WORKER_TEST_STORE_URI").is_none() {
        // PostgreSQL stays outside the user namespace so initdb runs as a nonroot user.
        let database = telchar_test_support::postgres::PostgresFixture::start();
        let status = Command::new("bash")
            .env("TELCHAR_COMPLETION_TEST_DATABASE", database.url())
            .arg(FIXTURE)
            .args([
                "/bin/sh",
                "-c",
                "export TELCHAR_GATEWAY_STORE_URI=\"$TELCHAR_WORKER_TEST_STORE_URI\" TELCHAR_GATEWAY_GC_ROOT_DIRECTORY=\"$TELCHAR_WORKER_STORE_ROOT/retention-roots\"; exec \"$@\"",
                "completion-test",
            ])
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture", "--test-threads=1"])
            .status()
            .unwrap();
        assert!(status.success(), "connected fixture failed: {status}");
        return;
    }

    let root = std::path::PathBuf::from(std::env::var_os("TELCHAR_WORKER_STORE_ROOT").unwrap());
    let url = std::env::var("TELCHAR_COMPLETION_TEST_DATABASE").unwrap();
    db::migrate(&url).unwrap();
    let database = db::Database::connect(&url)
        .unwrap()
        .with_post_build_hooks(true);
    let callback = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let callback_address = callback.local_addr().unwrap();
    let scheduler = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let scheduler_address = scheduler.local_addr().unwrap();
    let secret = root.join("callback-secret");
    std::fs::write(&secret, "disposable-local-callback-secret").unwrap();
    std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
    let worker_socket = root.join("worker.sock");
    let config_path = root.join("service.toml");
    std::fs::write(
        &config_path,
        format!(
            r#"route_trivial_local = false
[backends.nomad_callback]
bind = "{callback_address}"
public_url = "ws://{callback_address}/callback"
[[backends.nomad]]
[backends.nomad.completion-test]
system = "x86_64-linux"
maximum_concurrent_builds = 1
endpoint = "http://{scheduler_address}"
namespace = "telchar"
driver = "raw_exec"
job_name_scope = "completion-test"
poll_interval_seconds = 1
runtime_limit_seconds = 120
transfer_endpoint = "ws://{callback_address}/callback"
[backends.nomad.completion-test.driver_config]
command = "/bin/true"
[backends.nomad.completion-test.resources]
cpu_mhz = 100
memory_mb = 128
disk_mb = 128
[backends.nomad.completion-test.transfer_authentication]
mode = "hmac"
key_id = "completion-test"
secret_file = "{}"
[backends.nomad.completion-test.store]
mode = "daemon"
uri = "unix://{}"
"#,
            secret.display(),
            worker_socket.display(),
        ),
    )
    .unwrap();
    let config = ServiceConfig::load_with_environment(&config_path, |_| None).unwrap();
    let request = telchar::build::BuildRequest::from_stored_derivation(
        DRV.as_bytes(),
        format!(r#"Derive([("out","{OUTPUT}","","")],[],[],"x86_64-linux","/bin/sh",["-e","-c","printf completed > $out"],[("out","{OUTPUT}"),("system","x86_64-linux"),("builder","/bin/sh"),("name","completion-timeout")])"#).as_bytes(),
        &[BackendTarget::new("completion-test", BackendKind::Nomad, "x86_64-linux", [] as [&str; 0]).unwrap()],
    ).unwrap();
    let context = telchar_telemetry::TraceContext::new(
        Some("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01".into()),
        None,
    )
    .unwrap();
    let job = render_job_for_features_with_trace_context_at_attempt(
        &config.nomad_backends()[0],
        request.shared_build_key().as_bytes(),
        &[] as &[&str],
        1,
        &context,
    )
    .unwrap();
    let job_id = job["Job"]["ID"].as_str().unwrap().to_owned();
    db::claim_shared_build_with_request(
        &database,
        DRV,
        &request.shared_build_digest(),
        "completion-test",
        BackendKind::Nomad,
        BackendKind::Nomad.capabilities(),
        Some(&job_id),
        &[OUTPUT],
        &request,
    )
    .unwrap();
    db::start_shared_build(&database, DRV).unwrap();
    let attempt = db::read_shared_build_attempt(&database, DRV)
        .unwrap()
        .unwrap();
    db::set_attempt_output_substitution(
        &database,
        attempt.attempt_id,
        config.output_substitution(),
    )
    .unwrap();
    db::record_shared_build_attempt_trace_context(&database, DRV, &job_id, &context).unwrap();

    // Boundary double: allocation identity lookup only; no scheduler or remote execution.
    let scheduler_thread = std::thread::spawn(move || {
        scheduler.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut stream = loop {
            match scheduler.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(
                        Instant::now() < deadline,
                        "allocation lookup did not arrive"
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("allocation listener: {error}"),
            }
        };
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut headers = Vec::new();
        while !headers.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            stream.read_exact(&mut byte).unwrap();
            headers.push(byte[0]);
            assert!(headers.len() < 16384);
        }
        assert!(
            String::from_utf8(headers)
                .unwrap()
                .starts_with("GET /v1/allocation/completion-allocation?namespace=telchar ")
        );
        let body = serde_json::json!({"ID":"completion-allocation", "Namespace":"telchar", "JobID":job_id,
            "TaskGroup":"build", "ClientStatus":"running", "TaskStates":{"build":{"State":"running"}}}).to_string();
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    });

    let roots = root.join("retention-roots");
    std::fs::create_dir(&roots).unwrap();
    std::fs::set_permissions(&roots, std::fs::Permissions::from_mode(0o700)).unwrap();
    let runtime = telchar::store::runtime::GatewayStoreRuntime::from_environment().unwrap();
    let endpoint =
        GatewayStoreEndpoint::parse(&std::env::var("TELCHAR_WORKER_TEST_STORE_URI").unwrap())
            .unwrap();
    // The lock owner signals only after flock succeeds, and stdin keeps it held until
    // the callback has returned. No sleep races with acquisition or release.
    let mut lock_owner = contended.then(|| {
        let mut child = Process(
            Command::new("flock")
                .args([
                    "--exclusive",
                    roots.to_str().unwrap(),
                    "sh",
                    "-c",
                    "printf 'locked\\n'; read release",
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let mut ready = String::new();
        BufReader::new(child.0.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        assert_eq!(ready, "locked\n");
        eprintln!("separate lock process ready; contention={contended}");
        child
    });

    let (completed_tx, completed_rx) = std::sync::mpsc::channel();
    let callback_database = database.clone();
    let callback_endpoint = endpoint.clone();
    let callback_thread = std::thread::spawn(move || {
        callback.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut connection = loop {
            match callback.accept() {
                Ok((connection, _)) => break connection,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "worker callback did not arrive");
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("callback listener: {error}"),
            }
        };
        let registry = telchar::shared_build::SharedBuildRegistry::new();
        let build_key = request.shared_build_key();
        let _leader = registry.acquire(&build_key);
        let started = Instant::now();
        let result = telchar::nomad::callback_service::serve_connection(
            &mut connection,
            config.nomad_callback().unwrap(),
            &callback_database,
            config.nomad_backends(),
            &callback_endpoint,
            Duration::from_secs(120),
            &registry,
            Some(&runtime),
            &telchar::service::transfer_limits::ObjectAdmissionState::new(&Default::default()),
            None,
        );
        completed_tx.send((result, started.elapsed())).unwrap();
    });
    let env = job["Job"]["TaskGroups"][0]["Tasks"][0]["Env"]
        .as_object()
        .unwrap();
    let worker_log = root.join("worker.log");
    let mut worker = Process(
        Command::new("bash")
            .arg(FIXTURE)
            .args([
                "/bin/sh",
                "-c",
                "ln -s \"$NIX_DAEMON_SOCKET_PATH\" \"$2\"; exec \"$1\"",
                "worker",
            ])
            .arg(env!("CARGO_BIN_EXE_telchar-nomad-worker"))
            .arg(&worker_socket)
            .envs(
                env.iter()
                    .map(|(name, value)| (name, value.as_str().unwrap())),
            )
            .env("NOMAD_ALLOC_ID", "completion-allocation")
            .env("NOMAD_JOB_ID", job["Job"]["ID"].as_str().unwrap())
            .env("NOMAD_NAMESPACE", "telchar")
            .env("NOMAD_TASK_NAME", "build")
            .stdout(std::fs::File::create(&worker_log).unwrap())
            .stderr(
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(&worker_log)
                    .unwrap(),
            )
            .spawn()
            .unwrap(),
    );
    let (result, elapsed) = completed_rx
        .recv_timeout(Duration::from_secs(75))
        .expect("bounded callback completion");
    if let Some(owner) = lock_owner.as_mut() {
        owner
            .0
            .stdin
            .take()
            .unwrap()
            .write_all(b"release\n")
            .unwrap();
        assert!(owner.0.wait().unwrap().success());
    }
    callback_thread.join().unwrap();
    scheduler_thread.join().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while worker.0.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "worker did not exit");
        std::thread::sleep(Duration::from_millis(10));
    }
    let worker_status = worker.0.wait().unwrap();
    eprintln!(
        "worker status={worker_status}\n{}",
        std::fs::read_to_string(&worker_log).unwrap()
    );
    eprintln!("callback result before state inspection: {result:?}");
    assert!(
        worker_status.success(),
        "real worker failed before completion"
    );

    let build = db::read_shared_build(&database, DRV).unwrap().unwrap();
    let attempt = db::read_shared_build_attempt(&database, DRV)
        .unwrap()
        .unwrap();
    let lease_id = format!("recovery-{}-0", attempt.attempt_id);
    let lease = db::read_store_lease(&database, &lease_id).unwrap().unwrap();
    let mut store = GatewayStoreConnection::connect(&endpoint).unwrap();
    assert!(store.is_valid_path(OUTPUT.as_bytes()).unwrap());
    assert_eq!(
        std::fs::read_link(roots.join(&lease_id)).unwrap(),
        std::path::Path::new(OUTPUT)
    );
    eprintln!(
        "callback elapsed={elapsed:?}, result={result:?}, durable build={:?}, attempt={:?}, ordinary output lease={:?}, result_metadata={:?}",
        build.state, attempt.state, lease.state, build.result_metadata
    );
    if contended {
        let error = result.expect_err("held retention-directory lock must time out");
        assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
        assert_eq!(error.raw_os_error(), Some(11));
        assert!(
            elapsed >= Duration::from_secs(30),
            "production lock timeout was bypassed"
        );
        assert!(elapsed < Duration::from_secs(70));
        assert!(
            matches!(
                build.state,
                db::SharedBuildState::Succeeded | db::SharedBuildState::Failed
            ),
            "retention lock error stranded successful output collection: build={:?}, attempt={:?}, error={error:?}",
            build.state,
            attempt.state
        );
    } else {
        result.unwrap();
        assert_eq!(build.state, db::SharedBuildState::Succeeded);
    }
}
