//! Connected Nomad tracing: scheduler allocation API is simulated; rendered task Env,
//! real worker process, authenticated callback, Nix build and gateway import are not.
use std::os::unix::fs::PermissionsExt;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;
use telchar::store::daemon::{GatewayStoreConnection, GatewayStoreEndpoint};

#[allow(dead_code)]
#[path = "../../../tests/telemetry/collector.rs"]
mod collector;

const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/worker-store.sh");
use std::io::{Read, Write};
use std::time::Instant;
use telchar::backend::{BackendKind, BackendTarget};
use telchar::nomad::backend::{
    deterministic_job_name, render_job_for_features_with_trace_context_at_attempt,
};
use telchar::persistence as db;
use telchar::service::config::ServiceConfig;

const TEST: &str = "rendered_environment_connects_real_worker_and_callback";

#[path = "../../telchar/tests/support/signed_input.rs"]
mod signed_input;

fn bind_selected_attempt_policy(
    database: &(impl db::DatabaseSource + ?Sized),
    derivation_path: &str,
    policy: telchar::service::config::OutputSubstitution,
) {
    let attempt = db::read_shared_build_attempt(database, derivation_path)
        .unwrap()
        .unwrap();
    db::set_attempt_output_substitution(database, attempt.attempt_id, policy).unwrap();
    assert_eq!(
        db::read_attempt_output_substitution(database, attempt.attempt_id).unwrap(),
        policy
    );
}

#[test]
fn rendered_environment_connects_real_worker_and_callback() {
    connected_callback(None, "zstd", false, false);
}

#[test]
fn admitted_predecessor_output_cannot_complete_successor() {
    connected_callback(Some(false), "zstd", false, false);
}

#[test]
fn admitted_predecessor_failure_cannot_fail_successor() {
    connected_callback(Some(true), "zstd", false, false);
}

#[test]
fn rendered_environment_connects_uncompressed_real_worker_and_callback() {
    connected_callback(None, "none", false, false);
}

#[test]
fn output_hook_failure_blocks_real_nomad_callback_success_and_publication() {
    connected_callback(None, "zstd", true, false);
}

#[test]
fn adopted_recovery_waits_for_callback_output_hook_success() {
    connected_callback(None, "zstd", false, true);
}

#[test]
fn adopted_recovery_waits_for_callback_output_hook_failure() {
    connected_callback(None, "zstd", true, true);
}

fn connected_callback(
    failed_build: Option<bool>,
    compression: &str,
    output_hook_failure: bool,
    concurrent_recovery: bool,
) {
    let stale = failed_build.is_some();
    if std::env::var_os("TELCHAR_WORKER_TEST_STORE_URI").is_none() {
        let database = telchar_test_support::postgres::PostgresFixture::start();
        let collector = collector::start_collector();
        let status = Command::new("bash")
            .env("TELCHAR_WORKER_TEST_DATABASE", database.url())
            .env("OTEL_EXPORTER_OTLP_ENDPOINT", collector.endpoint())
            .env("OTEL_EXPORTER_OTLP_PROTOCOL", "grpc")
            .arg(FIXTURE)
            .args([
                "/bin/sh",
                "-c",
                "export TELCHAR_GATEWAY_STORE_URI=\"$TELCHAR_WORKER_TEST_STORE_URI\" TELCHAR_GATEWAY_GC_ROOT_DIRECTORY=\"$TELCHAR_WORKER_STORE_ROOT/hook_delivery-roots\"; exec \"$@\"",
                "hook-trace",
            ])
            .arg(std::env::current_exe().unwrap())
            .args([
                "--exact",
                match failed_build {
                    Some(true) => "admitted_predecessor_failure_cannot_fail_successor",
                    Some(false) => {
                        "admitted_predecessor_output_cannot_complete_successor"
                    }
                    None if concurrent_recovery && output_hook_failure => "adopted_recovery_waits_for_callback_output_hook_failure",
                    None if concurrent_recovery => "adopted_recovery_waits_for_callback_output_hook_success",
                    None if output_hook_failure => "output_hook_failure_blocks_real_nomad_callback_success_and_publication",
                    None if compression == "none" => "rendered_environment_connects_uncompressed_real_worker_and_callback",
                    None => TEST,
                },
                "--nocapture",
                "--test-threads=1",
            ])
            .status()
            .unwrap();
        assert!(status.success());
        if output_hook_failure || concurrent_recovery {
            return;
        }
        if stale {
            assert!(collector.has_log_event("nomad.callback.connection_failed"));
            if failed_build == Some(true) {
                assert!(collector.has_log_event("nomad.callback.output_collection.completed"));
            }
            collector.assert_no_private_markers(&["private-nomad-trace-secret"]);
            return;
        }
        let parent = collector.spans("telchar", "backend.execution");
        let execution = collector.spans("telchar-nomad-worker", "worker.execution");
        assert_eq!(parent.len(), 1);
        assert_eq!(execution.len(), 1);
        collector::Collector::assert_child(&parent[0], &execution[0]);
        let phases = collector.spans("telchar-nomad-worker", "worker.phase");
        for name in [
            "manifest",
            "resolve-inputs",
            "import-inputs",
            "build",
            "return-outputs",
        ] {
            let phase = phases
                .iter()
                .find(|span| collector::Collector::has_attribute(&span.attributes, "phase", name))
                .unwrap();
            collector::Collector::assert_child(&execution[0], phase);
        }
        let manifest = phases
            .iter()
            .find(|span| collector::Collector::has_attribute(&span.attributes, "phase", "manifest"))
            .unwrap();
        let callbacks = collector.spans("telchar", "nomad.callback.execution");
        assert_eq!(callbacks.len(), 1);
        collector::Collector::assert_child(manifest, &callbacks[0]);
        let exports = collector.spans("telchar", "nomad.gateway.export_inputs");
        let builds = collector.spans("telchar", "nomad.gateway.build_and_collect");
        let collections = collector.spans("telchar", "nomad.gateway.collect_outputs");
        assert_eq!(exports.len(), 1);
        assert_eq!(builds.len(), 1);
        assert_eq!(collections.len(), 1);
        collector::Collector::assert_child(&callbacks[0], &exports[0]);
        collector::Collector::assert_child(&callbacks[0], &builds[0]);
        collector::Collector::assert_child(&builds[0], &collections[0]);
        for operation in [
            "connect",
            "handshake",
            "query_path_info",
            "nar_from_path",
            "add_to_store_nar",
        ] {
            collector.assert_histogram_attributes(
                "telchar.store.operation.duration",
                &[("operation", operation), ("outcome", "success")],
                0.0,
            );
        }
        for side in ["source", "destination"] {
            collector.assert_histogram_attributes(
                "telchar.transfer.io.duration",
                &[("side", side), ("outcome", "success")],
                0.0,
            );
        }
        for name in [
            "telchar.post_build_hook.pending",
            "telchar.post_build_hook.oldest_age",
        ] {
            assert!(
                collector.metric_names().contains(name),
                "missing metric {name}"
            );
        }
        collector.assert_counter_attribute(
            "telchar.post_build_hook.abandoned",
            "failure_class",
            "retry-exhausted",
            1,
        );
        collector.assert_gauge("telchar.post_build_hook.pending", 0.0);
        collector.assert_gauge("telchar.post_build_hook.oldest_age", 0.0);
        collector.assert_counter("telchar.post_build_hook.runs", "succeeded", 1);
        collector.assert_histogram_sample("telchar.post_build_hook.duration", "succeeded", 0.0);
        collector.assert_no_private_markers(&["private-nomad-trace-secret"]);
        collector.assert_metric_attributes_are_bounded();
        if let Some(path) = std::env::var_os("TELCHAR_NOMAD_TRACE_ARTIFACT") {
            collector.write_trace_artifact(path);
        }
        return;
    }
    let telemetry = telchar_telemetry::Telemetry::initialize("telchar", "test").unwrap();
    let root = std::path::PathBuf::from(std::env::var_os("TELCHAR_WORKER_STORE_ROOT").unwrap());
    let database = std::env::var("TELCHAR_WORKER_TEST_DATABASE").unwrap();
    db::migrate(&database).unwrap();
    let callback = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let callback_address = callback.local_addr().unwrap();
    let scheduler = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let scheduler_address = scheduler.local_addr().unwrap();
    let secret = root.join("nomad-secret");
    std::fs::write(&secret, "private-nomad-trace-secret").unwrap();
    std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
    let store_uri = std::env::var("TELCHAR_WORKER_TEST_STORE_URI").unwrap();
    // Stable operator-selected endpoint, resolved to the private worker daemon by
    // the fake raw_exec launcher; the rendered Env itself is consumed unchanged.
    let worker_socket = root.join("nomad-worker.sock");
    let worker_store_uri = format!("unix://{}", worker_socket.display());
    let config_path = root.join("nomad.toml");
    std::fs::write(
        &config_path,
        format!(
            r#"
route_trivial_local = false
[backends.nomad_callback]
bind = "{callback_address}"
public_url = "ws://{callback_address}/callback"

[[backends.nomad]]
[backends.nomad.trace-test]
system = "x86_64-linux"
maximum_concurrent_builds = 1
endpoint = "http://{scheduler_address}"
namespace = "telchar"
driver = "raw_exec"
job_name_scope = "trace-test"
poll_interval_seconds = 1
runtime_limit_seconds = 60
transfer_endpoint = "ws://{callback_address}/callback"
transfer_compression = "{compression}"

[backends.nomad.trace-test.driver_config]
command = "/bin/true"
[backends.nomad.trace-test.resources]
cpu_mhz = 100
memory_mb = 128
disk_mb = 128
[backends.nomad.trace-test.transfer_authentication]
mode = "hmac"
key_id = "trace-test"
secret_file = "{}"
[backends.nomad.trace-test.store]
mode = "daemon"
uri = "{worker_store_uri}"
"#,
            secret.display()
        ),
    )
    .unwrap();
    let completion =
        !stale && compression == "zstd" && !output_hook_failure && !concurrent_recovery;
    let completion_context = root.join("completion-context.json");
    if completion {
        for name in ["worker", "gateway"] {
            let generated = Command::new("nix-store")
                .args(["--generate-binary-cache-key", &format!("{name}.test-1")])
                .arg(root.join(format!("{name}.key")))
                .arg(root.join(format!("{name}.pub")))
                .output()
                .unwrap();
            assert!(generated.status.success(), "{generated:?}");
            assert!(
                generated.stdout.is_empty() && generated.stderr.is_empty(),
                "{generated:?}"
            );
        }
        let helper = root.join("complete.py");
        std::fs::write(&helper, format!(r#"
import json, os, subprocess, sys
context = json.load(sys.stdin)
assert context['version'] == 1
assert context['outcome'] == 'built'
assert context['execution']['allocation_id'] == 'trace-allocation'
assert 'TELCHAR_TRANSFER_CAPABILITY' not in os.environ
assert 'NOMAD_TOKEN_telchar_transfer' not in os.environ
assert os.environ['NOMAD_TOKEN_artifact_authorization'] == 'private-completion-token'
assert context['observed']['build_request_started_at'] <= context['observed']['build_result_received_at']
for output in context['outputs']:
    result = subprocess.run(['nix', '--extra-experimental-features', 'nix-command', 'store', 'sign', '--store', context['store_uri'], '--key-file', '{}', output['path']], capture_output=True)
    assert result.returncode == 0, result.stderr
    assert result.stdout == b'' and result.stderr == b'added 1 signatures\n', result
with open('{}', 'w') as target:
    json.dump(context, target)
"#, root.join("worker.key").display(), completion_context.display())).unwrap();
        let extra = format!(
            r#"
[backends.nomad.trace-test.completion_hook]
command = ["python3", "{}"]
timeout_seconds = 10
failure_policy = "fail"
[[backends.nomad.trace-test.workload_identities]]
name = "artifact_authorization"
audiences = ["artifact-service"]
ttl_seconds = 3600
env = true
file = false
"#,
            helper.display()
        );
        use std::io::Write;
        std::fs::OpenOptions::new()
            .append(true)
            .open(&config_path)
            .unwrap()
            .write_all(extra.as_bytes())
            .unwrap();
    }
    let config = ServiceConfig::load_from_default(&config_path).unwrap();
    let backend = &config.nomad_backends()[0];
    let output = "/nix/store/00000000000000000000000000000000-nomad-trace-output";
    let drv = "/nix/store/00000000000000000000000000000000-nomad-trace.drv";
    let input_endpoint = GatewayStoreEndpoint::parse(&store_uri).unwrap();
    let input = signed_input::add_input(&input_endpoint, &root);
    let input_keys = signed_input::sign_input(&input_endpoint, &root, &input);
    signed_input::verify_input(&store_uri, &input, &input_keys);
    let started = root.join("build-started");
    let release = root.join("build-release");
    let script = if stale {
        assert!(
            Command::new("mkfifo")
                .arg(&release)
                .status()
                .unwrap()
                .success()
        );
        format!(
            "> {}; read release < {}; {}",
            started.display(),
            release.display(),
            if failed_build == Some(true) {
                "exit 1"
            } else {
                "printf connected-nomad > $out"
            },
        )
    } else {
        "printf connected-nomad-log >&2; printf connected-nomad > $out".to_owned()
    };
    let derivation = format!(
        r#"Derive([("out","{output}","","")],[],["{input}"],"x86_64-linux","/bin/sh",["-e","-c","{script}"],[("out","{output}"),("system","x86_64-linux"),("builder","/bin/sh"),("name","nomad-trace")])"#
    );
    let request = telchar::build::BuildRequest::from_stored_derivation(
        drv.as_bytes(),
        derivation.as_bytes(),
        &[BackendTarget::new(
            "trace-test",
            BackendKind::Nomad,
            "x86_64-linux",
            [] as [&str; 0],
        )
        .unwrap()],
    )
    .unwrap();
    let parent = tracing::info_span!(parent: None, "backend.execution");
    let entered = parent.enter();
    let context = telchar_telemetry::TraceContext::capture_current();
    let job = render_job_for_features_with_trace_context_at_attempt(
        backend,
        request.shared_build_key().as_bytes(),
        &[] as &[&str],
        2,
        &context,
    )
    .unwrap();
    let job_id = job["Job"]["ID"].as_str().unwrap().to_owned();
    let predecessor_job = deterministic_job_name(backend, request.shared_build_key().as_bytes());
    db::claim_shared_build_with_request(
        &database,
        drv,
        &request.shared_build_digest(),
        "trace-test",
        BackendKind::Nomad,
        BackendKind::Nomad.capabilities(),
        Some(&predecessor_job),
        &[output],
        &request,
    )
    .unwrap();
    db::start_shared_build(&database, drv).unwrap();
    bind_selected_attempt_policy(&database, drv, config.output_substitution());
    db::retry_shared_build(
        &database,
        drv,
        &predecessor_job,
        &job_id,
        "nomad-infrastructure-lost",
        &serde_json::json!({"reason": "predecessor terminated"}),
    )
    .unwrap();
    bind_selected_attempt_policy(&database, drv, config.output_substitution());
    db::record_shared_build_attempt_trace_context(&database, drv, &job_id, &context).unwrap();
    let scheduler_job = job_id.clone();
    let scheduler_thread = std::thread::spawn(move || {
        scheduler.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        let (mut stream, _) = loop {
            match scheduler.accept() {
                Ok(connection) => break connection,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(
                        Instant::now() < deadline,
                        "allocation verification deadline"
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("scheduler fixture: {error}"),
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
                .starts_with("GET /v1/allocation/trace-allocation?namespace=telchar ")
        );
        let body = serde_json::json!({"ID":"trace-allocation", "Namespace":"telchar", "JobID":scheduler_job,
            "TaskGroup":"build", "ClientStatus":"running", "TaskStates":{"build":{"State":"running"}}}).to_string();
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    });
    let endpoint = GatewayStoreEndpoint::parse(&store_uri).unwrap();
    let hook_delivery_roots = root.join("hook_delivery-roots");
    std::fs::create_dir(&hook_delivery_roots).unwrap();
    std::fs::set_permissions(&hook_delivery_roots, std::fs::Permissions::from_mode(0o700)).unwrap();
    let hook_delivery_store =
        telchar::store::runtime::GatewayStoreRuntime::from_environment().unwrap();
    let hook_delivery_database = db::Database::connect(&database)
        .unwrap()
        .with_post_build_hooks(true);
    let log_attempt = db::read_shared_build_attempt(&database, drv)
        .unwrap()
        .unwrap();
    let log_directory = root.join("logs");
    std::fs::create_dir(&log_directory).unwrap();
    let registry = telchar::shared_build::SharedBuildRegistry::new().with_attempt_logs(
        telchar::service::archive::AttemptLogs::new(
            log_directory.clone(),
            1048576,
            1048576,
            4,
            8388608,
        ),
    );
    let registry = Arc::new(registry);
    let build_key = request.shared_build_key();
    let _leader = registry.acquire(&build_key);
    let processed = root.join("processed-outputs");
    let release_hook = root.join("release-hook");
    let hook_command = format!(
        "cat >> \"$1\"; {}{}",
        if concurrent_recovery {
            "while [ ! -e \"$2\" ]; do sleep 0.01; done; "
        } else {
            ""
        },
        if output_hook_failure {
            "exit 7"
        } else {
            "true"
        }
    );
    let output_hook = telchar::service::output_hook::OutputHook::new(
        "/bin/sh",
        [
            "-c",
            &hook_command,
            "output",
            processed.to_str().unwrap(),
            release_hook.to_str().unwrap(),
        ],
        Duration::from_secs(10),
        1024,
    )
    .unwrap();
    let recovery_hook = output_hook.clone();
    let recovery_thread = if concurrent_recovery {
        let database = hook_delivery_database.clone();
        let endpoint = endpoint.clone();
        let runtime = hook_delivery_store.clone();
        let processed = processed.clone();
        Some(std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            while std::fs::read(&processed).unwrap_or_default().is_empty() {
                assert!(
                    Instant::now() < deadline,
                    "callback did not enter output hook"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            let build = db::read_shared_build(&database, drv).unwrap().unwrap();
            assert_eq!(build.state, db::SharedBuildState::Collecting);
            let (checked_tx, checked_rx) = std::sync::mpsc::channel();
            let (finished_tx, finished_rx) = std::sync::mpsc::channel();
            let database_for_recovery = database.clone();
            let recovery = std::thread::spawn(move || {
                let mut outputs = ObservedRecoveryOutputs {
                    inner: telchar::shared_build::recovery::GatewaySharedBuildOutputStore::new(
                        endpoint,
                    )
                    .hook_delivery_retention(runtime.retention().unwrap())
                    .output_hook(Some(recovery_hook)),
                    checked: checked_tx,
                };
                let result = telchar::shared_build::recovery::reconcile_shared_builds(
                    &database_for_recovery,
                    Duration::from_secs(60),
                    vec![build],
                    &mut outputs,
                    &mut MonitoringBackend,
                );
                finished_tx.send(result).unwrap();
            });
            checked_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(
                finished_rx
                    .recv_timeout(Duration::from_millis(200))
                    .is_err()
            );
            let invocations = std::fs::read_to_string(&processed).unwrap().lines().count();
            // Release even on the red path so neither callback nor recovery is stranded.
            std::fs::write(release_hook, b"release").unwrap();
            let outcome = finished_rx
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .unwrap();
            recovery.join().unwrap();
            assert_eq!(
                invocations, 1,
                "callback and recovery ran concurrent output hooks"
            );
            assert_eq!(outcome.succeeded, usize::from(!output_hook_failure));
            assert_eq!(outcome.failed, usize::from(output_hook_failure));
            assert_eq!(
                std::fs::read_to_string(processed).unwrap().lines().count(),
                1
            );
        }))
    } else {
        None
    };
    let mut callback_service = telchar::nomad::callback_service::NomadCallbackService::start(
        callback,
        config.nomad_callback().unwrap().clone(),
        hook_delivery_database.clone(),
        config.nomad_backends().to_vec(),
        endpoint.clone(),
        Duration::from_secs(60),
        Arc::clone(&registry),
        Some(hook_delivery_store.clone()),
        telchar::service::transfer_limits::ObjectAdmissionState::new(&Default::default()),
        Some(output_hook),
    )
    .unwrap();
    let env = job["Job"]["TaskGroups"][0]["Tasks"][0]["Env"]
        .as_object()
        .unwrap();
    let mut worker = Command::new("bash");
    worker
        .arg(FIXTURE)
        .arg("/bin/sh")
        .args([
            "-c",
            "ln -s \"$NIX_DAEMON_SOCKET_PATH\" \"$2\"; \"$1\"; status=$?; if [ -n \"$SIGNED_INPUT\" ]; then nix --extra-experimental-features nix-command store verify --store \"$TELCHAR_WORKER_TEST_STORE_URI\" --no-contents --sigs-needed 2 --option trusted-public-keys \"$INPUT_KEYS\" \"$SIGNED_INPUT\" || exit 90; fi; exit \"$status\"", 
            "nomad-worker",
        ])
        .arg(env!("CARGO_BIN_EXE_telchar-nomad-worker"))
        .arg(&worker_socket)
        .envs(
            env.iter()
                .map(|(name, value)| (name, value.as_str().unwrap())),
        )
        .env("NOMAD_ALLOC_ID", "trace-allocation")
        .env("NOMAD_JOB_ID", &job_id)
        .env("NOMAD_NAMESPACE", "telchar")
        .env("NOMAD_TASK_NAME", "build")
        .env("SIGNED_INPUT", if stale { "" } else { &input })
        .env("INPUT_KEYS", &input_keys);
    if completion {
        worker.env(
            "NOMAD_TOKEN_artifact_authorization",
            "private-completion-token",
        );
    }
    worker
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut release_pipe = stale.then(|| {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&release)
            .unwrap()
    });
    let mut child = worker.spawn().unwrap();
    let successor = if stale {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !started.exists() {
            if Instant::now() >= deadline {
                let _ = child.kill();
                let output = child.wait_with_output().unwrap();
                panic!(
                    "worker build marker deadline: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        db::retry_shared_build(
            &database,
            drv,
            &job_id,
            "successor-job",
            "nomad-infrastructure-lost",
            &serde_json::json!({"reason": "fixture rotation"}),
        )
        .unwrap();
        bind_selected_attempt_policy(&database, drv, config.output_substitution());
        let successor = db::read_shared_build(&database, drv).unwrap().unwrap();
        release_pipe
            .as_mut()
            .unwrap()
            .write_all(b"release\n")
            .unwrap();
        Some(successor)
    } else {
        None
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let output = child.wait_with_output().unwrap();
            panic!(
                "worker exit deadline: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let result = child.wait_with_output().unwrap();
    if !stale {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let mut connection = postgres::Client::connect(&database, postgres::NoTls).unwrap();
            let row = connection.query_opt("SELECT object_key, complete FROM attempt_log_archives WHERE attempt_id = $1 AND state = 'available'", &[&log_attempt.attempt_id]).unwrap();
            if let Some(row) = row {
                assert!(row.get::<_, bool>(1));
                let path: String = row.get(0);
                let bytes = zstd::stream::decode_all(std::fs::File::open(path).unwrap()).unwrap();
                assert!(String::from_utf8_lossy(&bytes).contains("connected-nomad-log"));
                break;
            }
            assert!(
                Instant::now() < deadline,
                "Nomad callback log was not archived"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    if let Some(successor) = successor {
        if failed_build == Some(true) {
            assert!(
                result.status.success(),
                "normal Nix failure completes worker transport"
            );
        } else {
            assert!(
                !result.status.success(),
                "stale worker must not receive successful output receipt"
            );
        }
        scheduler_thread.join().unwrap();
        callback_service.shutdown().unwrap();
        assert_eq!(
            db::read_shared_build(&database, drv).unwrap().unwrap(),
            successor
        );
        let mut store = GatewayStoreConnection::connect(&endpoint).unwrap();
        assert!(!store.is_valid_path(output.as_bytes()).unwrap());
        drop(entered);
        drop(parent);
        telemetry.shutdown();
        return;
    }
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    scheduler_thread.join().unwrap();
    callback_service.shutdown().unwrap();
    if let Some(recovery) = recovery_thread {
        recovery.join().unwrap();
    }
    let mut store = GatewayStoreConnection::connect(&endpoint).unwrap();
    assert!(store.is_valid_path(output.as_bytes()).unwrap());
    assert_eq!(std::fs::read(output).unwrap(), b"connected-nomad");
    if completion {
        let context: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&completion_context).unwrap()).unwrap();
        assert_eq!(context["outputs"][0]["path"], output);
        let before = store.query_path_info(output.as_bytes()).unwrap().unwrap();
        assert!(
            before
                .signatures()
                .iter()
                .any(|signature| signature.starts_with(b"worker.test-1:"))
        );
        let signed = Command::new("nix")
            .args([
                "--extra-experimental-features",
                "nix-command",
                "store",
                "sign",
                "--store",
                &store_uri,
                "--key-file",
            ])
            .arg(root.join("gateway.key"))
            .arg(output)
            .output()
            .unwrap();
        assert!(signed.status.success(), "{signed:?}");
        assert!(signed.stdout.is_empty(), "{signed:?}");
        assert_eq!(signed.stderr, b"added 1 signatures\n");
        let keys = format!(
            "{} {}",
            std::fs::read_to_string(root.join("worker.pub"))
                .unwrap()
                .trim(),
            std::fs::read_to_string(root.join("gateway.pub"))
                .unwrap()
                .trim()
        );
        let verified = Command::new("nix")
            .args([
                "--extra-experimental-features",
                "nix-command",
                "store",
                "verify",
                "--store",
                &store_uri,
                "--no-contents",
                "--sigs-needed",
                "2",
                "--option",
                "trusted-public-keys",
                &keys,
                output,
            ])
            .output()
            .unwrap();
        assert!(verified.status.success(), "{verified:?}");
        let after = store.query_path_info(output.as_bytes()).unwrap().unwrap();
        assert_eq!(after.signatures().len(), 2);
        assert!(
            before
                .signatures()
                .iter()
                .all(|signature| after.signatures().contains(signature))
        );
    }
    assert_eq!(
        serde_json::from_slice::<Vec<String>>(&std::fs::read(&processed).unwrap()).unwrap(),
        [output]
    );
    if output_hook_failure {
        let build = db::read_shared_build(&database, drv).unwrap().unwrap();
        assert_eq!(build.state, db::SharedBuildState::Failed);
        assert_eq!(
            build.failure_classification.as_deref(),
            Some("output-hook-failure")
        );
        assert_eq!(
            db::post_build_hooks_backlog(&hook_delivery_database)
                .unwrap()
                .0,
            0
        );
        assert_eq!(std::fs::read_dir(&hook_delivery_roots).unwrap().count(), 0);
        drop(entered);
        drop(parent);
        telemetry.shutdown();
        return;
    }

    assert_eq!(
        db::read_shared_build(&database, drv)
            .unwrap()
            .unwrap()
            .state,
        db::SharedBuildState::Succeeded
    );
    assert_eq!(
        db::post_build_hooks_backlog(&hook_delivery_database)
            .unwrap()
            .0,
        1
    );
    assert_eq!(std::fs::read_dir(&hook_delivery_roots).unwrap().count(), 2);
    let uploaded = root.join("published-outputs");
    let hook = telchar::service::post_build_hook::PostBuildHook::new(
        "/bin/sh",
        ["-c", "cat > \"$1\"", "publish", uploaded.to_str().unwrap()],
        Duration::from_secs(5),
        1024,
    )
    .unwrap();
    let owner = Arc::new(
        telchar::service::singleton_ownership::SingletonOwnership::acquire(
            &database,
            Duration::from_secs(30),
        )
        .unwrap(),
    );
    let owned_database = hook_delivery_database.with_ownership(&owner);
    let mut publisher = telchar::service::daemon_services::HookDeliveryService::start(
        Arc::clone(&owner),
        owned_database.clone(),
        Some(hook),
        Default::default(),
        hook_delivery_store.clone(),
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while db::post_build_hooks_backlog(&owned_database).unwrap().0 != 0
        || std::fs::read_dir(&hook_delivery_roots).unwrap().count() != 1
    {
        publisher.check().unwrap();
        assert!(Instant::now() < deadline, "owned publisher did not finish");
        std::thread::sleep(Duration::from_millis(10));
    }
    publisher.shutdown().unwrap();
    let outputs: Vec<String> = serde_json::from_slice(&std::fs::read(uploaded).unwrap()).unwrap();
    assert_eq!(outputs, [output]);

    let attempt = db::read_shared_build_attempt(&owned_database, drv)
        .unwrap()
        .unwrap();
    let lease = db::read_store_lease(
        &owned_database,
        &format!("recovery-{}-0", attempt.attempt_id),
    )
    .unwrap()
    .expect("completed callback must retain retrieval independently of hook delivery");
    assert_eq!(lease.store_path, output);
    assert_eq!(lease.purpose, db::StoreLeasePurpose::Output);
    assert_eq!(lease.state, db::StoreLeaseState::Active);
    assert!(lease.expires_at.unwrap() > std::time::SystemTime::now());
    assert_eq!(std::fs::read_dir(&hook_delivery_roots).unwrap().count(), 1);
    assert_eq!(db::post_build_hooks_backlog(&owned_database).unwrap().0, 0);
    let deletion = Command::new("nix-store")
        .args(["--store", "daemon", "--delete", output])
        .output()
        .unwrap();
    assert!(
        !deletion.status.success(),
        "retained callback output was collected"
    );
    let diagnostic = String::from_utf8_lossy(&deletion.stderr);
    assert!(diagnostic.contains("alive"), "{diagnostic}");
    let info = store.query_path_info(output.as_bytes()).unwrap().unwrap();
    let mut retrieved = Vec::new();
    store
        .nar_from_path(output.as_bytes(), info.nar_size(), &mut retrieved)
        .unwrap();
    assert!(
        retrieved
            .windows(b"connected-nomad".len())
            .any(|bytes| bytes == b"connected-nomad")
    );
    let expired_drv = "/nix/store/11111111111111111111111111111111-hook_delivery-expired.drv";
    db::claim_shared_build(
        &owned_database,
        expired_drv,
        &[2; 32],
        "local",
        BackendKind::Local,
        BackendKind::Local.capabilities(),
        None,
        &[output],
    )
    .unwrap();
    db::start_shared_build(&owned_database, expired_drv).unwrap();
    bind_selected_attempt_policy(&owned_database, expired_drv, config.output_substitution());
    db::collect_shared_build(&owned_database, expired_drv).unwrap();
    telchar::service::hook_delivery::prepare_outputs(
        &owned_database,
        expired_drv,
        hook_delivery_store.retention().unwrap().as_mut(),
        &[output.to_owned()],
    )
    .unwrap();
    db::complete_shared_build_success(
        &owned_database,
        expired_drv,
        &serde_json::json!({}),
        Duration::from_secs(60),
    )
    .unwrap();
    let hook = telchar::service::post_build_hook::PostBuildHook::new(
        "/bin/false",
        [] as [&str; 0],
        Duration::from_secs(1),
        1024,
    )
    .unwrap();
    assert!(
        telchar::service::hook_delivery::run_attempt(
            &owned_database,
            &hook,
            Duration::from_secs(30),
            telchar::service::hook_delivery::HookDeliveryPolicy {
                maximum_age: Duration::from_nanos(1),
                ..Default::default()
            },
            None
        )
        .unwrap()
    );
    telchar::service::hook_delivery::reconcile_released_roots(
        &owned_database,
        hook_delivery_store.retention().unwrap().as_mut(),
    )
    .unwrap();
    assert_eq!(
        db::read_shared_build(&owned_database, expired_drv)
            .unwrap()
            .unwrap()
            .state,
        db::SharedBuildState::Succeeded
    );
    drop(entered);
    drop(parent);
    telemetry.shutdown();
}

struct MonitoringBackend;
impl telchar::shared_build::recovery::RecoveryBackend for MonitoringBackend {
    fn capabilities(
        &self,
        _: &str,
    ) -> Option<(BackendKind, telchar::backend::BackendCapabilities)> {
        Some((BackendKind::Nomad, BackendKind::Nomad.capabilities()))
    }
    fn adopt(
        &mut self,
        _: &db::SharedBuild,
    ) -> std::io::Result<telchar::shared_build::recovery::AdoptedExecution> {
        Ok(telchar::shared_build::recovery::AdoptedExecution::Monitoring)
    }
}

struct ObservedRecoveryOutputs {
    inner: telchar::shared_build::recovery::GatewaySharedBuildOutputStore,
    checked: std::sync::mpsc::Sender<()>,
}
impl telchar::shared_build::recovery::SharedBuildOutputStore for ObservedRecoveryOutputs {
    fn contains_all(&mut self, outputs: &[String]) -> std::io::Result<bool> {
        let result = self.inner.contains_all(outputs)?;
        self.checked.send(()).unwrap();
        Ok(result)
    }
    fn validate_outputs(&mut self, request: &telchar::build::BuildRequest) -> std::io::Result<()> {
        self.inner.validate_outputs(request)
    }
    fn retain_outputs(
        &mut self,
        database: &dyn db::DatabaseSource,
        build: &db::SharedBuild,
        retention: Duration,
    ) -> std::io::Result<()> {
        self.inner.retain_outputs(database, build, retention)
    }
    fn protect_hook_delivery(
        &mut self,
        database: &dyn db::DatabaseSource,
        build: &db::SharedBuild,
    ) -> std::io::Result<()> {
        self.inner.protect_hook_delivery(database, build)
    }
    fn discard_outputs(
        &mut self,
        database: &dyn db::DatabaseSource,
        build: &db::SharedBuild,
    ) -> std::io::Result<()> {
        self.inner.discard_outputs(database, build)
    }
    fn run_output_hook(&mut self, outputs: &[String]) -> std::io::Result<()> {
        self.inner.run_output_hook(outputs)
    }
}
