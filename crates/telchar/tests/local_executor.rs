//! Tests local executor contracts and failure boundaries, including local executors implement the backend contract.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use nix_worker_protocol::{ProtocolSessionLimits, WorkerReader};
use telchar::backend::local::{GatewayStoreExecutor, NixStoreExecutor, UnavailableBuildExecutor};
use telchar::backend::{
    BackendKind, BackendTarget, BuildBackend, BuildExecution, BuildStatus, OutputTrust,
};
use telchar::build::BuildRequest;
use telchar::fixture::nix::NixFixture;
use telchar::store::daemon::GatewayStoreEndpoint;

// Forked helpers can inherit another fixture's script write descriptor until exec.
static HELPER_PROCESSES: std::sync::Mutex<()> = std::sync::Mutex::new(());

const DERIVATION_PATH: &[u8] =
    b"/nix/store/00000000000000000000000000000000-telchar-local-executor.drv";
const OUTPUT_PATH: &[u8] = b"/nix/store/11111111111111111111111111111111-telchar-local-executor";

#[test]
fn local_executors_implement_the_backend_contract() {
    fn assert_backend<T: BuildBackend>() {}

    assert_backend::<GatewayStoreExecutor>();
    assert_backend::<NixStoreExecutor>();
    assert_backend::<UnavailableBuildExecutor>();
}

#[test]
fn build_execution_retains_only_the_admitted_build_and_control_metadata() {
    let build = admitted_request();
    let mut request = BuildExecution::new("request-1", &build, Duration::from_secs(30))
        .expect("execution request is valid");

    assert_eq!(request.request_id(), "request-1");
    assert_eq!(request.build(), &build);
    assert_eq!(request.timeout(), Duration::from_secs(30));
    assert_eq!(
        request.trace_context(),
        &telchar_telemetry::TraceContext::default()
    );
    let trace_context = telchar_telemetry::TraceContext::new(
        Some("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01".into()),
        None,
    )
    .expect("trace context validates");
    request.set_trace_context(trace_context.clone());
    assert_eq!(request.trace_context(), &trace_context);
    assert_eq!(request.target_name(), None);
    request
        .set_target_name("builder-a")
        .expect("target name records");
    assert_eq!(request.target_name(), Some("builder-a"));
    assert!(BuildExecution::new("", &build, Duration::from_secs(30)).is_err());
    assert!(BuildExecution::new("request-1", &build, Duration::ZERO).is_err());
}

#[test]
fn executor_uses_fixed_helper_and_store_endpoint_without_shell_interpolation() {
    let _guard = HELPER_PROCESSES.lock().unwrap();
    let root = unique_root("arguments");
    fs::create_dir_all(&root).expect("fixture root creates");
    let helper = root.join("record-helper");
    let record = root.join("record.json");
    fs::write(
        &helper,
        format!(
            "#!/bin/sh\nset -eu\nprintf '%s\\n' \"$#\" > '{}'\nprintf '%s\\n' \"$1\" >> '{}'\ncat >> '{}'\nprintf '{{\"version\":1,\"success\":true,\"status\":\"built\",\"outputs\":[[\"out\",\"{}\"]]}}\\n'\n",
            record.display(),
            record.display(),
            record.display(),
            String::from_utf8_lossy(OUTPUT_PATH),
        ),
    )
    .expect("helper writes");
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).expect("helper is executable");

    let build = admitted_request();
    let request = BuildExecution::new(
        "request-$(touch should-not-exist)",
        &build,
        Duration::from_secs(5),
    )
    .expect("execution request is valid");
    let mut executor = NixStoreExecutor::new(&helper, "unix:///fixed-gateway.sock")
        .expect("executor config is valid");
    let result = executor.execute(&request).expect("fake helper succeeds");

    assert_eq!(result.status(), BuildStatus::Built);
    assert_eq!(result.outputs(), &[(b"out".to_vec(), OUTPUT_PATH.to_vec())]);
    let recorded = fs::read_to_string(&record).expect("record reads");
    let mut lines = recorded.lines();
    assert_eq!(
        lines.next(),
        Some("1"),
        "helper receives one fixed argument"
    );
    assert_eq!(lines.next(), Some("unix:///fixed-gateway.sock"));
    let body: serde_json::Value =
        serde_json::from_str(&lines.collect::<Vec<_>>().join("\n")).expect("request is JSON");
    assert_eq!(body["version"], 1);
    assert_eq!(body["request_id"], "request-$(touch should-not-exist)");
    assert_eq!(
        body["derivation_path"].as_str(),
        Some(std::str::from_utf8(DERIVATION_PATH).expect("derivation path is UTF-8"))
    );
    assert_eq!(body["system"], "x86_64-linux");
    assert!(!root.join("should-not-exist").exists());
    fs::remove_dir_all(root).expect("fixture cleans");
}

#[test]
fn built_and_already_valid_results_have_output_trust() {
    let _guard = HELPER_PROCESSES.lock().unwrap();
    for (status, expected_status) in [
        ("built", BuildStatus::Built),
        ("already-valid", BuildStatus::AlreadyValid),
    ] {
        let root = unique_root(status);
        fs::create_dir_all(&root).expect("fixture root creates");
        let helper = root.join("build-helper");
        fs::write(
            &helper,
            format!(
                "#!/bin/sh\nset -eu\ncat >/dev/null\nprintf '{{\"version\":1,\"success\":true,\"status\":\"{status}\",\"outputs\":[[\"out\",\"{}\"]]}}\\n'\n",
                String::from_utf8_lossy(OUTPUT_PATH),
            ),
        )
        .expect("helper writes");
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700))
            .expect("helper is executable");
        fs::File::open(&helper)
            .expect("helper closes before execution")
            .sync_all()
            .expect("helper syncs");
        let build = admitted_request();
        let request = BuildExecution::new(status, &build, Duration::from_secs(5))
            .expect("execution request is valid");
        let mut executor = NixStoreExecutor::new(&helper, "unix:///fixed-gateway.sock")
            .expect("executor config is valid");

        let result = executor.execute(&request).expect("helper response parses");

        assert_eq!(result.status(), expected_status);
        assert_eq!(result.output_trust(), OutputTrust::TrustedExecutor);
        fs::remove_dir_all(root).expect("fixture cleans");
    }
}

#[test]
fn executor_streams_bounded_helper_logs_before_returning_result() {
    let _guard = HELPER_PROCESSES.lock().unwrap();
    let root = unique_root("logs");
    fs::create_dir_all(&root).expect("fixture root creates");
    let helper = root.join("log-helper");
    fs::write(
        &helper,
        format!(
            "#!/bin/sh\nset -eu\ncat >/dev/null\nprintf 'first log\\n' >&2\nprintf 'second log\\n' >&2\nprintf '{{\"version\":1,\"success\":true,\"status\":\"built\",\"outputs\":[[\"out\",\"{}\"]]}}\\n'\n",
            String::from_utf8_lossy(OUTPUT_PATH),
        ),
    )
    .expect("helper writes");
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).expect("helper is executable");
    let build = admitted_request();
    let request = BuildExecution::new("logs", &build, Duration::from_secs(5))
        .expect("execution request is valid");
    let mut executor = NixStoreExecutor::new(&helper, "unix:///fixed-gateway.sock")
        .expect("executor config is valid");
    let mut logs = Vec::new();

    let result = executor
        .execute_with_logs(&request, &mut |chunk| {
            logs.extend_from_slice(chunk);
            Ok(())
        })
        .expect("fake helper succeeds");

    assert_eq!(result.status(), BuildStatus::Built);
    assert_eq!(logs, b"first log\nsecond log\n");
    fs::remove_dir_all(root).expect("fixture cleans");
}

#[test]
fn executor_streams_logs_larger_than_the_result_limit() {
    let _guard = HELPER_PROCESSES.lock().unwrap();
    let root = unique_root("large-logs");
    fs::create_dir_all(&root).expect("fixture root creates");
    let helper = root.join("log-helper");
    fs::write(
        &helper,
        format!(
            "#!/bin/sh\nset -eu\ncat >/dev/null\nhead -c 131072 /dev/zero | tr '\\0' x >&2\nprintf '{{\"version\":1,\"success\":true,\"status\":\"built\",\"outputs\":[[\"out\",\"{}\"]]}}\\n'\n",
            String::from_utf8_lossy(OUTPUT_PATH),
        ),
    )
    .expect("helper writes");
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).expect("helper is executable");
    let build = admitted_request();
    let request = BuildExecution::new("large-logs", &build, Duration::from_secs(5))
        .expect("execution request is valid");
    let mut executor = NixStoreExecutor::new(&helper, "unix:///fixed-gateway.sock")
        .expect("executor config is valid");
    let mut log_bytes = 0;

    executor
        .execute_with_logs(&request, &mut |chunk| {
            log_bytes += chunk.len();
            Ok(())
        })
        .expect("large logs stream without retained-output failure");

    assert_eq!(log_bytes, 131072);
    fs::remove_dir_all(root).expect("fixture cleans");
}

#[test]
fn log_writer_failure_kills_and_reaps_the_helper() {
    let _guard = HELPER_PROCESSES.lock().unwrap();
    let root = unique_root("log-writer-failure");
    fs::create_dir_all(&root).expect("fixture root creates");
    let helper = root.join("log-helper");
    let pid_path = root.join("pid");
    fs::write(
        &helper,
        format!(
            "#!/bin/sh\nset -eu\nprintf '%s\\n' \"$$\" > '{}'\ncat >/dev/null\nprintf 'build log\\n' >&2\nsleep 30\n",
            pid_path.display()
        ),
    )
    .expect("helper writes");
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).expect("helper is executable");
    let build = admitted_request();
    let request = BuildExecution::new("log-writer-failure", &build, Duration::from_secs(5))
        .expect("execution request is valid");
    let mut executor = NixStoreExecutor::new(&helper, "unix:///fixed-gateway.sock")
        .expect("executor config is valid");

    let error = executor
        .execute_with_logs(&request, &mut |_| {
            Err(std::io::Error::other("writer closed"))
        })
        .expect_err("log writer failure must fail execution");

    assert_eq!(error.to_string(), "writer closed");
    let pid = fs::read_to_string(&pid_path).expect("helper recorded PID");
    let status = std::process::Command::new("kill")
        .args(["-0", pid.trim()])
        .stderr(Stdio::null())
        .status()
        .expect("process liveness query runs");
    assert!(
        !status.success(),
        "helper remains alive after log writer failure"
    );
    fs::remove_dir_all(root).expect("fixture cleans");
}

#[test]
fn cancellation_kills_and_reaps_a_silent_helper() {
    let _guard = HELPER_PROCESSES.lock().unwrap();
    let root = unique_root("cancelled");
    fs::create_dir_all(&root).expect("fixture root creates");
    let helper = root.join("cancelled-helper");
    let pid_path = root.join("pid");
    fs::write(
        &helper,
        format!(
            "#!/bin/sh\nset -eu\nprintf '%s\\n' \"$$\" > '{}'\ncat >/dev/null\nsleep 30\n",
            pid_path.display()
        ),
    )
    .expect("helper writes");
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).expect("helper is executable");
    let build = admitted_request();
    let request = BuildExecution::new("cancelled", &build, Duration::from_secs(5))
        .expect("execution request is valid");
    let mut executor = NixStoreExecutor::new(&helper, "unix:///fixed-gateway.sock")
        .expect("executor config is valid");

    let error = executor
        .execute_with_cancellation(&request, &mut |_| Ok(()), &mut || match fs::read_to_string(
            &pid_path,
        ) {
            Ok(pid) => Ok(pid.ends_with('\n')),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        })
        .expect_err("cancelled request must stop execution");

    assert_eq!(error.kind(), std::io::ErrorKind::ConnectionAborted);
    let pid = fs::read_to_string(&pid_path).expect("helper recorded PID");
    let status = std::process::Command::new("kill")
        .args(["-0", pid.trim()])
        .stderr(Stdio::null())
        .status()
        .expect("process liveness query runs");
    assert!(!status.success(), "cancelled helper remains alive");
    fs::remove_dir_all(root).expect("fixture cleans");
}

#[test]
fn executor_rejects_malformed_success_output_sets() {
    let _guard = HELPER_PROCESSES.lock().unwrap();
    for (label, response) in [
        (
            "missing",
            "{\"version\":1,\"success\":true,\"status\":\"built\",\"outputs\":[]}",
        ),
        (
            "extra",
            "{\"version\":1,\"success\":true,\"status\":\"built\",\"outputs\":[[\"out\",\"/nix/store/11111111111111111111111111111111-telchar-local-executor\"],[\"extra\",\"/nix/store/22222222222222222222222222222222-extra\"]]}",
        ),
        (
            "wrong-name",
            "{\"version\":1,\"success\":true,\"status\":\"built\",\"outputs\":[[\"wrong\",\"/nix/store/11111111111111111111111111111111-telchar-local-executor\"]]}",
        ),
        (
            "wrong-path",
            "{\"version\":1,\"success\":true,\"status\":\"built\",\"outputs\":[[\"out\",\"/nix/store/22222222222222222222222222222222-wrong\"]]}",
        ),
        (
            "duplicate",
            "{\"version\":1,\"success\":true,\"status\":\"built\",\"outputs\":[[\"out\",\"/nix/store/11111111111111111111111111111111-telchar-local-executor\"],[\"out\",\"/nix/store/11111111111111111111111111111111-telchar-local-executor\"]]}",
        ),
        (
            "unsupported-status",
            "{\"version\":1,\"success\":true,\"status\":\"substituted\",\"outputs\":[[\"out\",\"/nix/store/11111111111111111111111111111111-telchar-local-executor\"]]}",
        ),
        (
            "helper-cannot-select-output-trust",
            "{\"version\":1,\"success\":true,\"status\":\"built\",\"outputs\":[[\"out\",\"/nix/store/11111111111111111111111111111111-telchar-local-executor\"]],\"trust\":\"provenance-proof\"}",
        ),
    ] {
        let root = unique_root(label);
        fs::create_dir_all(&root).expect("fixture root creates");
        let helper = root.join("hostile-helper");
        fs::write(
            &helper,
            format!("#!/bin/sh\nset -eu\ncat >/dev/null\nprintf '%s\\n' '{response}'\n"),
        )
        .expect("helper writes");
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700))
            .expect("helper is executable");
        let build = admitted_request();
        let request = BuildExecution::new("hostile", &build, Duration::from_secs(5))
            .expect("execution request is valid");
        let mut executor = NixStoreExecutor::new(&helper, "unix:///fixed-gateway.sock")
            .expect("executor config is valid");

        let error = executor
            .execute(&request)
            .expect_err("{label} helper response must fail closed");
        assert_eq!(
            error.kind(),
            std::io::ErrorKind::InvalidData,
            "{label}: {error}"
        );
        fs::remove_dir_all(root).expect("fixture cleans");
    }
}

#[test]
fn executor_rejects_oversized_or_malformed_helper_output() {
    let _guard = HELPER_PROCESSES.lock().unwrap();
    for label in ["oversized", "malformed"] {
        let root = unique_root(label);
        fs::create_dir_all(&root).expect("fixture root creates");
        let helper = root.join("hostile-helper");
        fs::write(
            &helper,
            format!(
                "#!/bin/sh\nset -eu\ncat >/dev/null\n{}",
                if label == "oversized" {
                    "head -c 65537 /dev/zero | tr '\\0' x\n"
                } else {
                    "printf 'not-json\\n'\n"
                }
            ),
        )
        .expect("helper writes");
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700))
            .expect("helper is executable");
        let build = admitted_request();
        let request = BuildExecution::new("hostile", &build, Duration::from_secs(5))
            .expect("execution request is valid");
        let mut executor = NixStoreExecutor::new(&helper, "unix:///fixed-gateway.sock")
            .expect("executor config is valid");

        let error = executor
            .execute(&request)
            .expect_err("hostile helper output must fail closed");
        assert!(
            matches!(
                error.kind(),
                std::io::ErrorKind::InvalidData | std::io::ErrorKind::Other
            ),
            "{label}: {error}"
        );
        fs::remove_dir_all(root).expect("fixture cleans");
    }
}

#[test]
fn executor_times_out_and_reaps_the_helper() {
    let _guard = HELPER_PROCESSES.lock().unwrap();
    let root = unique_root("timeout");
    fs::create_dir_all(&root).expect("fixture root creates");
    let helper = root.join("slow-helper");
    let pid_path = root.join("pid");
    fs::write(
        &helper,
        format!(
            "#!/bin/sh\nset -eu\nprintf '%s\\n' \"$$\" > '{}'\ncat >/dev/null\nsleep 30\n",
            pid_path.display()
        ),
    )
    .expect("helper writes");
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).expect("helper is executable");
    let build = admitted_request();
    let request = BuildExecution::new("timeout", &build, Duration::from_millis(100))
        .expect("execution request is valid");
    let mut executor = NixStoreExecutor::new(&helper, "unix:///fixed-gateway.sock")
        .expect("executor config is valid");

    let error = executor
        .execute(&request)
        .expect_err("slow helper must time out");
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    let pid = fs::read_to_string(&pid_path).expect("helper recorded PID");
    let status = std::process::Command::new("kill")
        .args(["-0", pid.trim()])
        .stderr(Stdio::null())
        .status()
        .expect("process liveness query runs");
    assert!(!status.success(), "timed-out helper remains alive");
    fs::remove_dir_all(root).expect("fixture cleans");
}

#[test]
fn gateway_log_failure_releases_saturated_worker() {
    let _guard = HELPER_PROCESSES.lock().unwrap();
    let Ok(store_uri) = std::env::var("TELCHAR_WORKER_TEST_STORE_URI") else {
        let status = std::process::Command::new("bash")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../tests/worker-store.sh"
            ))
            .arg(std::env::current_exe().expect("test executable resolves"))
            .args([
                "--exact",
                "gateway_log_failure_releases_saturated_worker",
                "--nocapture",
            ])
            .status()
            .expect("canonical fixture starts");
        assert!(status.success());
        return;
    };
    let endpoint = GatewayStoreEndpoint::parse(&store_uri).expect("endpoint parses");
    let (sender, receiver) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let build = admitted_request_with_builder(
            b"while true; do printf 'saturated-build-log-012345678901234567890123456789\\n' >&2; done",
        );
        let request = BuildExecution::new("log-failure", &build, Duration::from_secs(10))
            .expect("execution request is valid");
        let mut executor = GatewayStoreExecutor::new(endpoint);
        let error = executor.execute_with_logs(
            &request,
            &mut |_| {
                std::thread::sleep(Duration::from_millis(200));
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "attachment closed",
                ))
            },
            &mut || Ok(false),
        );
        sender
            .send(error.map(|_| ()))
            .expect("owner receives result");
    });
    let result = receiver.recv_timeout(Duration::from_secs(5));
    assert!(
        result.is_ok(),
        "log failure left daemon worker blocked: {result:?}"
    );
    let error = result.unwrap().unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe, "{error:?}");
    worker.join().expect("executor joins");
}

#[test]
fn gateway_executor_sends_fixed_output_authority_to_nix_daemon() {
    let _guard = HELPER_PROCESSES.lock().unwrap();
    let fixture = NixFixture::create().expect("Nix fixture creates");
    let mut store = fixture
        .start_daemon(telchar::fixture::nix::TrustMode::Trusted)
        .expect("Nix daemon starts");
    let build = admitted_fixed_output_request();
    let request = BuildExecution::new("fixed-output", &build, Duration::from_secs(30))
        .expect("execution request is valid");
    let endpoint = GatewayStoreEndpoint::parse(&store.store_url()).expect("endpoint parses");
    let mut executor = GatewayStoreExecutor::new(endpoint);

    let error = executor
        .execute(&request)
        .expect_err("private store rejects unregistered derivation");
    assert_eq!(error.kind(), std::io::ErrorKind::Other);
    store.stop().expect("daemon stops");
    fixture.cleanup().expect("fixture cleans");
}

#[test]
fn gateway_executor_rejects_zero_exit_when_expected_output_is_missing() {
    let _guard = HELPER_PROCESSES.lock().unwrap();
    let fixture = NixFixture::create().expect("Nix fixture creates");
    let mut store = fixture
        .start_daemon(telchar::fixture::nix::TrustMode::Trusted)
        .expect("Nix daemon starts");
    let build = admitted_request_with_builder(b"exit 0");
    let request = BuildExecution::new("missing-output", &build, Duration::from_secs(30))
        .expect("execution request is valid");
    let endpoint = GatewayStoreEndpoint::parse(&store.store_url()).expect("endpoint parses");
    let mut executor = GatewayStoreExecutor::new(endpoint);

    let error = executor
        .execute(&request)
        .expect_err("private store rejects unregistered derivation");
    assert_eq!(error.kind(), std::io::ErrorKind::Other);
    store.stop().expect("daemon stops");
    fixture.cleanup().expect("fixture cleans");
}

fn admitted_request() -> BuildRequest {
    admitted_request_with_builder(b"printf telchar-local-executor > $out")
}

fn admitted_fixed_output_request() -> BuildRequest {
    admitted_request_with_authority(
        b"printf wrong-fixed-output > $out",
        b"sha256",
        b"0000000000000000000000000000000000000000000000000000000000000000",
    )
}

fn admitted_request_with_builder(builder_command: &[u8]) -> BuildRequest {
    admitted_request_with_authority(builder_command, b"", b"")
}

fn admitted_request_with_authority(
    builder_command: &[u8],
    hash_algorithm: &[u8],
    hash: &[u8],
) -> BuildRequest {
    let mut wire = Vec::new();
    write_string(&mut wire, DERIVATION_PATH);
    write_integer(&mut wire, 1);
    write_string(&mut wire, b"out");
    write_string(&mut wire, OUTPUT_PATH);
    write_string(&mut wire, hash_algorithm);
    write_string(&mut wire, hash);
    write_integer(&mut wire, 0);
    write_string(&mut wire, b"x86_64-linux");
    write_string(&mut wire, b"/bin/sh");
    write_integer(&mut wire, 2);
    write_string(&mut wire, b"-c");
    write_string(&mut wire, builder_command);
    write_integer(&mut wire, 4);
    for (key, value) in [
        (b"builder".as_slice(), b"/bin/sh".as_slice()),
        (b"name".as_slice(), b"telchar-local-executor".as_slice()),
        (b"out".as_slice(), OUTPUT_PATH),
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
    BuildRequest::from_worker_request(
        &worker,
        &[BackendTarget::new(
            "fixture",
            BackendKind::Local,
            "x86_64-linux",
            [] as [&str; 0],
        )
        .expect("backend parses")],
    )
    .expect("request admits")
}

fn write_integer(output: &mut Vec<u8>, value: u64) {
    output.extend_from_slice(&value.to_le_bytes());
}

fn write_string(output: &mut Vec<u8>, value: &[u8]) {
    write_integer(output, value.len() as u64);
    output.extend_from_slice(value);
    output.extend_from_slice(&[0; 7][..(8 - value.len() % 8) % 8]);
}

fn unique_root(label: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "telchar-local-executor-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock follows epoch")
            .as_nanos()
    ))
}

#[test]
fn gateway_executor_preserves_exit_three_and_live_logs() {
    let _guard = HELPER_PROCESSES.lock().unwrap();
    let expression = r#"derivation { name = "telchar-exit-three"; system = builtins.currentSystem; builder = "/bin/sh"; args = [ "-c" "echo telchar-exit-three >&2; exit 3" ]; }"#;
    let instantiated = std::process::Command::new("nix-instantiate")
        .args(["--store", "local", "--expr", expression])
        .output()
        .unwrap();
    assert!(instantiated.status.success(), "{instantiated:?}");
    let drv = String::from_utf8(instantiated.stdout)
        .unwrap()
        .trim()
        .to_owned();
    let build = BuildRequest::from_stored_derivation(
        drv.as_bytes(),
        &fs::read(&drv).unwrap(),
        &[
            BackendTarget::new("local", BackendKind::Local, "x86_64-linux", [] as [&str; 0])
                .unwrap(),
        ],
    )
    .unwrap();
    let request = BuildExecution::new("exit-three", &build, Duration::from_secs(30)).unwrap();
    let mut executor = GatewayStoreExecutor::new(
        GatewayStoreEndpoint::parse("unix:///nix/var/nix/daemon-socket/socket").unwrap(),
    );
    let mut logs = Vec::new();
    let result = executor
        .execute_with_logs(
            &request,
            &mut |chunk| {
                logs.extend_from_slice(chunk);
                Ok(())
            },
            &mut || Ok(false),
        )
        .unwrap();
    let failure = result.failure().expect("ordinary failure");
    assert_eq!(failure.status, 3);
    assert!(
        failure.message.contains("exit code 3"),
        "{}",
        failure.message
    );
    assert!(String::from_utf8_lossy(&logs).contains("telchar-exit-three"));
    assert!(result.outputs().is_empty());
}

#[test]
fn local_preparation_obeys_cancellation_and_one_execution_budget() {
    use std::io::{Read, Write};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    use std::time::Instant;
    fn word(stream: &mut UnixStream) -> u64 {
        let mut bytes = [0; 8];
        stream.read_exact(&mut bytes).unwrap();
        u64::from_le_bytes(bytes)
    }
    fn send(stream: &mut UnixStream, value: u64) {
        stream.write_all(&value.to_le_bytes()).unwrap();
    }
    fn text(stream: &mut UnixStream, bytes: &[u8]) {
        send(stream, bytes.len() as u64);
        stream.write_all(bytes).unwrap();
        stream
            .write_all(&[0; 7][..(8 - bytes.len() % 8) % 8])
            .unwrap();
    }
    for cancel in [true, false] {
        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("daemon.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let stalled = Arc::new(AtomicBool::new(false));
        let seen = stalled.clone();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(4)))
                .unwrap();
            assert_eq!(word(&mut stream), nix_worker_protocol::CLIENT_WORKER_MAGIC);
            word(&mut stream);
            send(&mut stream, nix_worker_protocol::SERVER_WORKER_MAGIC);
            send(
                &mut stream,
                nix_worker_protocol::LATEST_WORKER_VERSION.to_wire(),
            );
            assert_eq!(word(&mut stream), 0);
            send(&mut stream, 0);
            assert_eq!(word(&mut stream), 0);
            assert_eq!(word(&mut stream), 0);
            text(&mut stream, b"2.34.8");
            send(&mut stream, 1);
            send(&mut stream, nix_worker_protocol::STDERR_LAST);
            assert_eq!(word(&mut stream), 11);
            let len = word(&mut stream) as usize;
            let mut path = vec![0; len + (8 - len % 8) % 8];
            stream.read_exact(&mut path).unwrap();
            send(&mut stream, nix_worker_protocol::STDERR_LAST);
            send(&mut stream, 1);
            // Spend part of the single budget before the cold input fetch stalls.
            assert_eq!(word(&mut stream), 31);
            assert_eq!(word(&mut stream), 1);
            let len = word(&mut stream) as usize;
            let mut path = vec![0; len + (8 - len % 8) % 8];
            stream.read_exact(&mut path).unwrap();
            assert_eq!(word(&mut stream), 0);
            std::thread::sleep(Duration::from_millis(350));
            send(&mut stream, nix_worker_protocol::STDERR_LAST);
            send(&mut stream, 0);
            assert_eq!(word(&mut stream), 10);
            let len = word(&mut stream) as usize;
            let mut path = vec![0; len + (8 - len % 8) % 8];
            stream.read_exact(&mut path).unwrap();
            seen.store(true, Ordering::SeqCst);
            // EnsurePath never answers; cancellation/deadline must shutdown the socket.
            let mut bytes = [0; 4096];
            while stream.read(&mut bytes).unwrap_or(0) > 0 {}
        });
        let mut value = serde_json::to_value(admitted_request()).unwrap();
        value["input_sources"] =
            serde_json::json!([b"/nix/store/22222222222222222222222222222222-cold-input".to_vec()]);
        let build: BuildRequest = serde_json::from_value(value).unwrap();
        let execution =
            BuildExecution::new("stalled-preparation", &build, Duration::from_millis(600)).unwrap();
        let mut executor = GatewayStoreExecutor::new(
            GatewayStoreEndpoint::parse(&format!("unix://{}", socket.display())).unwrap(),
        );
        let start = Instant::now();
        let error = executor
            .execute_with_logs(&execution, &mut |_| Ok(()), &mut || {
                Ok(cancel && stalled.load(Ordering::SeqCst))
            })
            .unwrap_err();
        let elapsed = start.elapsed();
        server.join().unwrap();
        if cancel {
            assert_eq!(error.kind(), std::io::ErrorKind::ConnectionAborted);
            assert!(
                elapsed < Duration::from_millis(650),
                "cancel ignored: {elapsed:?}"
            );
        } else {
            assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
            assert!(
                elapsed < Duration::from_millis(850),
                "budget restarted: {elapsed:?}"
            );
        }
    }
}

#[test]
fn saturated_daemon_backlog_obeys_cancellation_and_deadline() {
    for mode in ["cancel", "deadline"] {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "saturated_daemon_backlog_child", "--nocapture"])
            .env("TELCHAR_BACKLOG_TEST_MODE", mode)
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let watchdog = std::time::Instant::now() + Duration::from_secs(3);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if std::time::Instant::now() >= watchdog {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("{mode}: executor blocked beyond watchdog on a full socket backlog");
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(status.success(), "{mode}: backlog child failed: {status}");
    }
}

#[test]
fn saturated_daemon_backlog_child() {
    use rustix::net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType};
    let Ok(mode) = std::env::var("TELCHAR_BACKLOG_TEST_MODE") else {
        return;
    };
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("daemon.sock");
    let address = SocketAddrUnix::new(&path).unwrap();
    let listener = rustix::net::socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
        None,
    )
    .unwrap();
    rustix::net::bind(&listener, &address).unwrap();
    rustix::net::listen(&listener, 1).unwrap();
    let mut queued = Vec::new();
    loop {
        let socket = rustix::net::socket_with(
            AddressFamily::UNIX,
            SocketType::STREAM,
            SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
            None,
        )
        .unwrap();
        match rustix::net::connect(&socket, &address) {
            Ok(()) => queued.push(socket),
            Err(rustix::io::Errno::AGAIN) => break,
            Err(error) => panic!("queue fill failed: {error}"),
        }
        assert!(queued.len() < 16, "listen backlog was not bounded");
    }
    assert!(!queued.is_empty());
    let build = admitted_request();
    let execution = BuildExecution::new("backlog", &build, Duration::from_millis(300)).unwrap();
    let mut executor = GatewayStoreExecutor::new(
        GatewayStoreEndpoint::parse(&format!("unix://{}", path.display())).unwrap(),
    );
    let started = std::time::Instant::now();
    let error = executor
        .execute_with_logs(&execution, &mut |_| Ok(()), &mut || {
            Ok(mode == "cancel" && started.elapsed() >= Duration::from_millis(100))
        })
        .unwrap_err();
    assert_eq!(
        error.kind(),
        if mode == "cancel" {
            std::io::ErrorKind::ConnectionAborted
        } else {
            std::io::ErrorKind::TimedOut
        }
    );
    assert!(started.elapsed() < Duration::from_millis(700));
}

#[test]
fn local_preparation_roots_then_freshly_checks_and_ensures_missing_inputs_in_order() {
    use std::io::{Read, Write};
    use std::os::unix::net::{UnixListener, UnixStream};

    fn word(stream: &mut UnixStream) -> u64 {
        let mut bytes = [0; 8];
        stream.read_exact(&mut bytes).unwrap();
        u64::from_le_bytes(bytes)
    }
    fn send(stream: &mut UnixStream, value: u64) {
        stream.write_all(&value.to_le_bytes()).unwrap();
    }
    fn text(stream: &mut UnixStream, bytes: &[u8]) {
        send(stream, bytes.len() as u64);
        stream.write_all(bytes).unwrap();
        stream
            .write_all(&[0; 7][..(8 - bytes.len() % 8) % 8])
            .unwrap();
    }
    fn read_text(stream: &mut UnixStream) -> Vec<u8> {
        let length = word(stream) as usize;
        let mut bytes = vec![0; length + (8 - length % 8) % 8];
        stream.read_exact(&mut bytes).unwrap();
        bytes.truncate(length);
        bytes
    }

    let root = tempfile::tempdir().unwrap();
    let socket = root.path().join("daemon.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let inputs = (0..4)
        .map(|i| format!("/nix/store/{i:032}-input").into_bytes())
        .collect::<Vec<_>>();
    let mut value = serde_json::to_value(admitted_request()).unwrap();
    value["input_sources"] = serde_json::json!(inputs);
    let build: BuildRequest = serde_json::from_value(value).unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        assert_eq!(word(&mut stream), nix_worker_protocol::CLIENT_WORKER_MAGIC);
        word(&mut stream);
        send(&mut stream, nix_worker_protocol::SERVER_WORKER_MAGIC);
        send(
            &mut stream,
            nix_worker_protocol::LATEST_WORKER_VERSION.to_wire(),
        );
        assert_eq!(word(&mut stream), 0);
        send(&mut stream, 0);
        assert_eq!(word(&mut stream), 0);
        assert_eq!(word(&mut stream), 0);
        text(&mut stream, b"2.34.8");
        send(&mut stream, 1);
        send(&mut stream, nix_worker_protocol::STDERR_LAST);
        for input in &inputs {
            assert_eq!(word(&mut stream), 11, "root every input before querying");
            assert_eq!(read_text(&mut stream), *input);
            send(&mut stream, nix_worker_protocol::STDERR_LAST);
            send(&mut stream, 1);
        }
        assert_eq!(word(&mut stream), 31, "perform a fresh validity query");
        assert_eq!(word(&mut stream), inputs.len() as u64);
        for input in &inputs {
            assert_eq!(read_text(&mut stream), *input);
        }
        assert_eq!(word(&mut stream), 0, "do not substitute in validity query");
        send(&mut stream, nix_worker_protocol::STDERR_LAST);
        send(&mut stream, 2);
        // A reply need not follow request order.
        text(&mut stream, &inputs[2]);
        text(&mut stream, &inputs[0]);
        for input in [&inputs[1], &inputs[3]] {
            assert_eq!(
                word(&mut stream),
                10,
                "ensure only missing paths, in request order"
            );
            assert_eq!(read_text(&mut stream), *input);
            send(&mut stream, nix_worker_protocol::STDERR_LAST);
            send(&mut stream, 1);
        }
        for input in &inputs {
            assert_eq!(word(&mut stream), 11, "build connection refreshes roots");
            assert_eq!(read_text(&mut stream), *input);
            send(&mut stream, nix_worker_protocol::STDERR_LAST);
            send(&mut stream, 1);
        }
        assert_eq!(word(&mut stream), 31, "recheck after ensure_path");
        assert_eq!(word(&mut stream), inputs.len() as u64);
        for input in &inputs {
            assert_eq!(read_text(&mut stream), *input);
        }
        assert_eq!(word(&mut stream), 0);
        send(&mut stream, nix_worker_protocol::STDERR_LAST);
        // An input disappeared after preparation. Reject before SetOptions/build.
        send(&mut stream, 3);
        for input in &inputs[..3] {
            text(&mut stream, input);
        }
        let mut byte = [0];
        assert_eq!(stream.read(&mut byte).unwrap(), 0);
    });
    let execution =
        BuildExecution::new("input-preparation", &build, Duration::from_secs(5)).unwrap();
    let mut executor = GatewayStoreExecutor::new(
        GatewayStoreEndpoint::parse(&format!("unix://{}", socket.display())).unwrap(),
    );
    let error = executor.execute(&execution).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    assert_eq!(error.to_string(), "prepared build input is unavailable");
    server.join().unwrap();
}
