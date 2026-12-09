//! Exercises assigned builds against a real daemon with an observable declining remote hook.

use std::collections::BTreeMap;
use std::fs;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use nix_worker_protocol::{
    BuildDerivationClientRequest, BuildDerivationOutputRequest, WorkerClient,
};
use telchar::backend::local::GatewayStoreExecutor;
use telchar::backend::static_ssh::StaticSshBackend;
use telchar::backend::{BackendKind, BackendTarget, BuildBackend, BuildExecution};
use telchar::build::BuildRequest;
use telchar::nomad::protocol::{
    BuildOutcome, BuildResultMetadata, BuildSpecification, Frame, FrameKind, InputManifest,
    NarMetadata, OutputReceipt, PathManifestEntry, ProtocolLimits, decode_metadata,
    encode_metadata, read_frame, write_frame,
};
use telchar::service::config::ServiceConfig;
use telchar::store::daemon::GatewayStoreEndpoint;
use telchar_nomad_worker::{WorkerConfig, receive_manifest};

struct Daemon(Child, PathBuf);

struct FetchDaemon(Child, PathBuf);

impl Drop for FetchDaemon {
    fn drop(&mut self) {
        self.0.kill().expect("fixture daemon terminates");
        self.0.wait().expect("fixture daemon reaps");
        if !std::thread::panicking() {
            let diagnostic = fs::read_to_string(&self.1).unwrap();
            for line in diagnostic.lines().filter(|line| line.contains("error:")) {
                assert!(
                    line.contains("hash mismatch")
                        || line.contains("404")
                        || line.contains("Cannot download")
                        || line.contains("interrupted by the user"),
                    "{diagnostic}"
                );
            }
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.0.kill().expect("fixture daemon terminates");
        self.0.wait().expect("fixture daemon reaps");
        let diagnostic = fs::read_to_string(&self.1).unwrap();
        assert!(!diagnostic.contains("error:"), "{diagnostic}");
    }
}

fn command(arguments: &[&str]) -> String {
    let output = Command::new(arguments[0])
        .args(&arguments[1..])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn instantiate(name: &str) -> BuildSpecification {
    instantiate_expression(
        name,
        &format!(
            "derivation {{ name = \"{name}\"; system = builtins.currentSystem; builder = \"/bin/sh\"; args = [ \"-c\" \"printf terminal > $out\" ]; }}"
        ),
    )
}

fn instantiate_expression(name: &str, expression: &str) -> BuildSpecification {
    let link = PathBuf::from(std::env::var_os("TELCHAR_EXECUTION_ROOT").unwrap()).join(name);
    let drv = command(&[
        "nix-instantiate",
        "--store",
        "local",
        "--add-root",
        link.to_str().unwrap(),
        "--expr",
        expression,
    ]);
    let drv = fs::canonicalize(drv).unwrap().to_str().unwrap().to_owned();
    let system = command(&[
        "nix-instantiate",
        "--eval",
        "--raw",
        "--expr",
        "builtins.currentSystem",
    ]);
    let target = BackendTarget::new("nomad", BackendKind::Nomad, &system, [] as [&str; 0]).unwrap();
    let request =
        BuildRequest::from_stored_derivation(drv.as_bytes(), &fs::read(&drv).unwrap(), &[target])
            .unwrap();
    BuildSpecification::from(&request)
}

fn wire_request(build: &BuildSpecification) -> Vec<u8> {
    fn integer(wire: &mut Vec<u8>, value: u64) {
        wire.extend_from_slice(&value.to_le_bytes());
    }
    fn string(wire: &mut Vec<u8>, value: &[u8]) {
        integer(wire, value.len() as u64);
        wire.extend_from_slice(value);
        wire.resize(wire.len() + (8 - value.len() % 8) % 8, 0);
    }
    let mut wire = Vec::new();
    string(&mut wire, &build.derivation_path);
    integer(&mut wire, build.outputs.len() as u64);
    for output in &build.outputs {
        for value in [
            &output.name,
            &output.path,
            &output.hash_algorithm,
            &output.hash,
        ] {
            string(&mut wire, value);
        }
    }
    integer(&mut wire, build.input_sources.len() as u64);
    for path in &build.input_sources {
        string(&mut wire, path);
    }
    string(&mut wire, build.system.as_bytes());
    string(&mut wire, &build.builder);
    integer(&mut wire, build.arguments.len() as u64);
    for argument in &build.arguments {
        string(&mut wire, argument);
    }
    integer(&mut wire, build.environment.len() as u64);
    for (key, value) in &build.environment {
        string(&mut wire, key);
        string(&mut wire, value);
    }
    integer(&mut wire, 0);
    wire
}

fn admit(build: &BuildSpecification, kind: BackendKind) -> BuildRequest {
    let wire = wire_request(build);
    let mut reader = nix_worker_protocol::WorkerReader::new(
        wire.as_slice(),
        nix_worker_protocol::ProtocolSessionLimits::DEFAULT,
    );
    let request = reader.complete_build_derivation().unwrap();
    BuildRequest::from_worker_request(
        &request,
        &[BackendTarget::new("fixture", kind, &build.system, [] as [&str; 0]).unwrap()],
    )
    .unwrap()
}

fn ordinary_build(build: &BuildSpecification, socket: &Path) {
    let stream = UnixStream::connect(socket).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut client = WorkerClient::connect(stream).unwrap();
    assert!(
        client.is_valid_path(&build.derivation_path).unwrap(),
        "drv must be registered"
    );
    let outputs = [BuildDerivationOutputRequest {
        name: b"out",
        path: &build.outputs[0].path,
        hash_algorithm: b"",
        hash: b"",
    }];
    client
        .build_derivation(
            &BuildDerivationClientRequest {
                drv_path: &build.derivation_path,
                outputs: &outputs,
                input_sources: &[],
                platform: build.system.as_bytes(),
                builder: &build.builder,
                arguments: &build.arguments,
                environment: &build.environment,
            },
            &mut |_| Ok(()),
        )
        .unwrap();
}

#[allow(clippy::result_large_err)]
fn select_protocol(
    _: &tungstenite::handshake::server::Request,
    mut response: tungstenite::handshake::server::Response,
) -> Result<tungstenite::handshake::server::Response, tungstenite::handshake::server::ErrorResponse>
{
    response.headers_mut().insert(
        "sec-websocket-protocol",
        "telchar-nomad-transfer-v1".parse().unwrap(),
    );
    Ok(response)
}

fn worker_build(build: BuildSpecification, uri: &str) {
    worker_build_result(build, uri, None);
}

fn worker_build_result(build: BuildSpecification, uri: &str, failure: Option<&str>) {
    worker_build_outcome(build, uri, failure, BuildOutcome::Built);
}

fn worker_build_outcome(
    build: BuildSpecification,
    uri: &str,
    failure: Option<&str>,
    expected: BuildOutcome,
) {
    worker_completion_outcome(build, uri, failure, expected, None);
}

fn worker_completion_outcome(
    build: BuildSpecification,
    uri: &str,
    failure: Option<&str>,
    expected: BuildOutcome,
    completion: Option<&str>,
) {
    let endpoint = GatewayStoreEndpoint::parse(uri).unwrap();
    let info = telchar::store::daemon::GatewayStoreConnection::connect(&endpoint)
        .unwrap()
        .query_path_info(&build.derivation_path)
        .unwrap();
    let entry = info.map(|info| PathManifestEntry {
        signatures: Vec::new(),
        path: String::from_utf8(build.derivation_path.clone()).unwrap(),
        nar_hash: info.nar_hash_hex().to_owned(),
        nar_size: info.nar_size(),
        references: vec![],
        deriver: None,
        content_address: info
            .content_address()
            .map(|value| String::from_utf8(value.to_vec()).unwrap()),
    });
    let endpoint_store = GatewayStoreEndpoint::parse(uri).unwrap();
    for path in &build.input_sources {
        telchar::store::daemon::GatewayStoreConnection::connect(&endpoint_store)
            .unwrap()
            .ensure_path(path)
            .unwrap();
    }
    let mut closure = telchar::store::closure::GatewayStoreClosureBackend::new(endpoint_store);
    let input_paths = telchar::store::closure::StoreClosureBackend::input_closure(
        &mut closure,
        &build.input_sources,
    )
    .unwrap()
    .into_iter()
    .map(|path| PathManifestEntry {
        signatures: vec![],
        path: path.store_path,
        nar_hash: path.nar_hash,
        nar_size: path.nar_size,
        references: path.references,
        deriver: path.deriver,
        content_address: path.content_address,
    })
    .collect::<Vec<_>>();
    let builtin = build.system == "builtin";
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("ws://{}/callback", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut socket = tungstenite::accept_hdr(stream, select_protocol).unwrap();
        socket.read().unwrap();
        let mut paths = input_paths;
        if build.system != "builtin"
            && let Some(entry) = entry
        {
            paths.push(entry);
        }
        let manifest = InputManifest {
            derivation_path: String::from_utf8(build.derivation_path.clone()).unwrap(),
            outputs: vec![String::from_utf8(build.outputs[0].path.clone()).unwrap()],
            build,
            paths,
        };
        let mut bytes = Vec::new();
        write_frame(
            &mut bytes,
            &Frame::new(
                FrameKind::InputManifest,
                encode_metadata(&manifest, 8 * 1024 * 1024).unwrap(),
                vec![],
            ),
            ProtocolLimits::new(8 * 1024 * 1024, 0),
        )
        .unwrap();
        socket
            .send(tungstenite::Message::Binary(bytes.into()))
            .unwrap();
        let mut nar = Vec::new();
        let mut metadata: Option<PathManifestEntry> = None;
        let mut logs = Vec::new();
        loop {
            let message = socket.read().unwrap();
            let frame = read_frame(
                &mut message.into_data().as_ref(),
                ProtocolLimits::new(8 * 1024 * 1024, 262144),
            )
            .unwrap();
            match frame.kind() {
                FrameKind::OutputMetadata => {
                    metadata = Some(decode_metadata(frame.metadata(), 8 * 1024 * 1024).unwrap());
                }
                FrameKind::OutputNar => {
                    let chunk: NarMetadata =
                        decode_metadata(frame.metadata(), 8 * 1024 * 1024).unwrap();
                    assert_eq!(chunk.offset, nar.len() as u64);
                    nar.extend_from_slice(frame.payload());
                    if chunk.final_chunk {
                        let mut bytes = Vec::new();
                        write_frame(
                            &mut bytes,
                            &Frame::new(
                                FrameKind::OutputReceipt,
                                encode_metadata(
                                    &OutputReceipt {
                                        path: chunk.path,
                                        accepted: true,
                                    },
                                    4096,
                                )
                                .unwrap(),
                                vec![],
                            ),
                            ProtocolLimits::new(4096, 0),
                        )
                        .unwrap();
                        socket
                            .send(tungstenite::Message::Binary(bytes.into()))
                            .unwrap();
                    }
                }
                FrameKind::LogChunk => logs.extend_from_slice(frame.payload()),
                FrameKind::BuildResult => {
                    let result: BuildResultMetadata =
                        decode_metadata(frame.metadata(), 65536).unwrap();
                    return (result, metadata, nar, logs);
                }
                _ => {}
            }
        }
    });
    let values = BTreeMap::from([
        ("TELCHAR_INPUT_SOURCE", "substituters"),
        ("TELCHAR_TRANSFER_ENDPOINT", endpoint.as_str()),
        ("TELCHAR_NIX_STORE_URI", uri),
        ("TELCHAR_TRANSFER_CHUNK_BYTES", "262144"),
        ("TELCHAR_MAXIMUM_MANIFEST_BYTES", "8388608"),
        ("TELCHAR_TRANSFER_IDLE_TIMEOUT_SECONDS", "30"),
        ("TELCHAR_SETUP_TIMEOUT_SECONDS", "30"),
        ("TELCHAR_OUTPUT_COLLECTION_TIMEOUT_SECONDS", "30"),
        ("TELCHAR_MAXIMUM_CONNECTION_LIFETIME_SECONDS", "60"),
        ("TELCHAR_MAXIMUM_DIAGNOSTIC_BYTES", "65536"),
        ("TELCHAR_TRANSFER_AUTHENTICATION", "workload-identity"),
        ("TELCHAR_BACKEND", "nomad-primary"),
        ("TELCHAR_NAMESPACE", "telchar"),
        ("TELCHAR_JOB_ID", "job-1"),
        ("TELCHAR_SHARED_BUILD_DIGEST", "digest-1"),
        ("TELCHAR_TASK", "build"),
        ("NOMAD_NAMESPACE", "telchar"),
        ("NOMAD_JOB_ID", "job-1"),
        ("NOMAD_ALLOC_ID", "allocation-1"),
        ("NOMAD_TASK_NAME", "build"),
        ("NOMAD_TOKEN_telchar_transfer", "fixture-token"),
    ]);
    let mut hook_values = BTreeMap::<String, String>::new();
    let capture = completion.map(|identity| {
        let root = PathBuf::from(std::env::var_os("TELCHAR_EXECUTION_ROOT").unwrap());
        let capture = root.join(format!("context-{identity}-{expected:?}.json"));
        let helper = root.join(format!("complete-{identity}-{expected:?}.py"));
        fs::write(&helper, format!(r#"
import json, os, sys
context = json.load(sys.stdin)
assert os.environ['NOMAD_TOKEN_artifact_authorization'] == '{identity}'
assert 'NOMAD_TOKEN_telchar_transfer' not in os.environ
assert context['execution']['allocation_id'] == '{identity}'
assert context['outcome'] == '{}'
assert 'environment' not in context
with open('{}', 'w') as target:
    json.dump(context, target)
"#, if expected == BuildOutcome::Built { "built" } else { "already-valid" }, capture.display())).unwrap();
        if identity.starts_with("hook-failure-") {
            use std::io::Write;
            fs::OpenOptions::new().append(true).open(&helper).unwrap().write_all(b"\nsys.exit(7)\n").unwrap();
        }
        hook_values.extend([
            ("TELCHAR_COMPLETION_HOOK".into(), serde_json::json!({"command": ["python3", helper.to_str().unwrap()], "timeout_seconds": 5, "failure_policy": if identity == "hook-failure-continue" { "continue" } else { "fail" }}).to_string()),
            ("TELCHAR_COMPLETION_ENVIRONMENT".into(), "[]".into()),
            ("TELCHAR_COMPLETION_IDENTITIES".into(), serde_json::json!([{"name":"artifact_authorization","audiences":["test"],"ttl_seconds":3600,"env":true,"file":false}]).to_string()),
            ("TELCHAR_RUNTIME_LIMIT_SECONDS".into(), "60".into()),
            ("NOMAD_TOKEN_artifact_authorization".into(), identity.into()),
            ("NOMAD_ALLOC_ID".into(), identity.into()),
            ("PATH".into(), std::env::var("PATH").unwrap()),
        ]);
        capture
    });
    let config = WorkerConfig::from_lookup(|name| {
        hook_values
            .get(name)
            .cloned()
            .or_else(|| values.get(name).map(|value| value.to_string()))
    })
    .unwrap();
    let mut session = receive_manifest(&config).unwrap();
    if session.manifest().build.output_substitution
        == telchar::service::config::OutputSubstitution::ForceOff
    {
        for path in &session.manifest().build.input_sources {
            let deleted = Command::new("nix-store")
                .args([
                    "--store",
                    "local",
                    "--delete",
                    "--ignore-liveness",
                    std::str::from_utf8(path).unwrap(),
                ])
                .output()
                .unwrap();
            assert!(deleted.status.success(), "{deleted:?}");
            assert!(!Path::new(std::str::from_utf8(path).unwrap()).exists());
        }
    }
    assert!(session.resolve_inputs(uri).unwrap().paths.is_empty());
    let mut expected_signatures = Vec::new();
    match (session.build(uri), failure) {
        (Ok(result), _) if !result.outputs().is_empty() => {
            let mut directory = PathBuf::from(std::env::var_os("TELCHAR_EXECUTION_ROOT").unwrap());
            if let Some(identity) = completion {
                directory = directory.join(format!("keys-{identity}-{expected:?}"));
                fs::create_dir_all(&directory).unwrap();
            }
            for name in ["builder", "gateway"] {
                let key = directory.join(format!("{name}.key"));
                let public = directory.join(format!("{name}.pub"));
                command(&[
                    "nix-store",
                    "--generate-binary-cache-key",
                    &format!("{name}.test-1"),
                    key.to_str().unwrap(),
                    public.to_str().unwrap(),
                ]);
                for (_, path) in result.outputs() {
                    let output = Command::new("nix")
                        .args([
                            "--extra-experimental-features",
                            "nix-command",
                            "store",
                            "sign",
                            "--store",
                            uri,
                            "--key-file",
                            key.to_str().unwrap(),
                            std::str::from_utf8(path).unwrap(),
                        ])
                        .output()
                        .unwrap();
                    assert!(output.status.success(), "{output:?}");
                    assert!(output.stdout.is_empty(), "{output:?}");
                    assert_eq!(
                        String::from_utf8(output.stderr).unwrap(),
                        "added 1 signatures\n"
                    );
                }
            }
            let endpoint = GatewayStoreEndpoint::parse(uri).unwrap();
            expected_signatures =
                telchar::store::daemon::GatewayStoreConnection::connect(&endpoint)
                    .unwrap()
                    .query_path_info(&result.outputs()[0].1)
                    .unwrap()
                    .unwrap()
                    .signatures()
                    .iter()
                    .map(|value| String::from_utf8(value.clone()).unwrap())
                    .collect();
            let returned = session.return_outputs(uri, &result);
            if completion == Some("hook-failure-fail") {
                assert_eq!(
                    returned.unwrap_err().to_string(),
                    "worker completion exited with status 7"
                );
            } else {
                returned.unwrap();
            }
        }
        (Ok(result), _) => session.return_outputs(uri, &result).unwrap(),
        (Err(error), Some(_)) => session.report_failure(&error, 65536).unwrap(),
        (result, expected) => {
            panic!("unexpected build result {result:?}; expected failure {expected:?}")
        }
    }
    drop(session);
    let (result, metadata, nar, logs) = server.join().unwrap();
    if let Some(capture) = capture {
        let context: serde_json::Value =
            serde_json::from_slice(&fs::read(capture).unwrap()).unwrap();
        assert_eq!(context["version"], 1);
        if let Some(metadata) = &metadata {
            assert_eq!(context["outputs"][0]["path"], metadata.path);
        }
    }
    if completion == Some("hook-failure-fail") {
        assert_eq!(result.outcome, BuildOutcome::Failed);
        assert_eq!(
            result.diagnostic.as_deref(),
            Some("worker completion exited with status 7")
        );
        assert!(result.nix_failure.is_none());
        assert!(metadata.is_none());
        assert!(nar.is_empty());
        return;
    }
    if let Some(diagnostic) = failure {
        assert_eq!(result.outcome, BuildOutcome::Failed);
        assert!(metadata.is_none());
        assert!(nar.is_empty());
        let logs = String::from_utf8(logs).unwrap();
        let failure = result
            .nix_failure
            .expect("Nix failure is distinct from infrastructure diagnostics");
        assert!(result.diagnostic.is_none());
        let diagnostic_text = failure.message;
        assert!(
            logs.contains(diagnostic) || diagnostic_text.contains(diagnostic),
            "logs={logs}; diagnostic={diagnostic_text}"
        );
    } else {
        assert_eq!(result.outcome, expected);
        let metadata = metadata.unwrap();
        assert_eq!(metadata.signatures, expected_signatures, "{metadata:?}");
        for name in ["builder.test-1:", "gateway.test-1:"] {
            assert!(
                metadata
                    .signatures
                    .iter()
                    .any(|value| value.starts_with(name)),
                "{metadata:?}"
            );
        }
        assert_eq!(metadata.nar_size, nar.len() as u64);
        use sha2::Digest;
        let hash = sha2::Sha256::digest(&nar)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        assert_eq!(metadata.nar_hash, hash);
        telchar::store::nar::stage_nar(nar.as_slice(), std::io::sink()).unwrap();
        if builtin {
            assert_eq!(
                telchar::store::nar::read_regular_nar(nar.as_slice(), 4096).unwrap(),
                b"deterministic builtin fetch\n"
            );
            assert!(metadata.content_address.is_some());
        }
    }
}

#[test]
fn concurrent_completion_hooks_isolate_credentials_and_distinguish_existing_outputs() {
    let Some(root) = std::env::var_os("TELCHAR_EXECUTION_ROOT") else {
        let output = Command::new("bash")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../scripts/test-execution-store.sh"
            ))
            .arg(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "concurrent_completion_hooks_isolate_credentials_and_distinguish_existing_outputs",
                "--test-threads=1",
                "--nocapture",
            ])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
        return;
    };
    let root = PathBuf::from(root);
    command(&["nix-store", "--store", "local", "--init"]);
    let log = root.join("daemon.log");
    let child = Command::new("nix-daemon")
        .stdout(Stdio::null())
        .stderr(fs::File::create(&log).unwrap())
        .spawn()
        .unwrap();
    let _daemon = Daemon(child, log);
    let socket = PathBuf::from(std::env::var_os("NIX_DAEMON_SOCKET_PATH").unwrap());
    let deadline = Instant::now() + Duration::from_secs(5);
    while !socket.exists() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    let uri = format!("unix://{}", socket.display());
    let first = instantiate("completion-first");
    let second = instantiate("completion-second");
    std::thread::scope(|scope| {
        for (build, identity) in [
            (first.clone(), "allocation-first"),
            (second.clone(), "allocation-second"),
        ] {
            let uri = &uri;
            scope.spawn(move || {
                worker_completion_outcome(build, uri, None, BuildOutcome::Built, Some(identity))
            });
        }
    });
    worker_completion_outcome(
        first,
        &uri,
        None,
        BuildOutcome::AlreadyValid,
        Some("allocation-first"),
    );
    for identity in ["hook-failure-continue", "hook-failure-fail"] {
        worker_completion_outcome(
            instantiate(identity),
            &uri,
            None,
            BuildOutcome::Built,
            Some(identity),
        );
    }
}

#[test]
fn builtin_fetch_executes_on_worker_daemon_and_returns_only_verified_outputs() {
    let Some(root) = std::env::var_os("TELCHAR_EXECUTION_ROOT") else {
        let output = Command::new("bash")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../scripts/test-execution-store.sh"
            ))
            .arg(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "builtin_fetch_executes_on_worker_daemon_and_returns_only_verified_outputs",
                "--test-threads=1",
                "--nocapture",
            ])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
        return;
    };
    let root = PathBuf::from(root);
    command(&["nix-store", "--store", "local", "--init"]);
    let log = root.join("daemon.log");
    let child = Command::new("nix-daemon")
        .env(
            "NIX_CONFIG",
            format!(
                "{}\nhashed-mirrors =\n",
                std::env::var("NIX_CONFIG").unwrap()
            ),
        )
        .stdout(Stdio::null())
        .stderr(fs::File::create(&log).unwrap())
        .spawn()
        .unwrap();
    let _daemon = FetchDaemon(child, log);
    let socket = PathBuf::from(std::env::var_os("NIX_DAEMON_SOCKET_PATH").unwrap());
    let deadline = Instant::now() + Duration::from_secs(5);
    while !socket.exists() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    let uri = format!("unix://{}", socket.display());
    let http = TcpListener::bind("127.0.0.1:0").unwrap();
    http.set_nonblocking(true).unwrap();
    let address = http.local_addr().unwrap();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let http_stop = stop.clone();
    let server = std::thread::spawn(move || {
        use std::io::{Read, Write};
        let mut requests = Vec::new();
        while !http_stop.load(std::sync::atomic::Ordering::Relaxed) {
            match http.accept() {
                Ok((mut stream, _)) => {
                    stream
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    let mut bytes = [0; 4096];
                    let count = stream.read(&mut bytes).unwrap();
                    let request = String::from_utf8_lossy(&bytes[..count]);
                    let missing = request.starts_with("GET /missing ");
                    requests.push(request.lines().next().unwrap().to_owned());
                    let (status, body) = if missing {
                        ("404 Not Found", "missing")
                    } else {
                        ("200 OK", "deterministic builtin fetch\n")
                    };
                    write!(stream, "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5))
                }
                Err(error) => panic!("HTTP fixture failed: {error}"),
            }
        }
        requests
    });
    use sha2::Digest;
    let expected_hash = sha2::Sha256::digest(b"deterministic builtin fetch\n")
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    for (name, route, hash, failure) in [
        ("fetch-success", "payload", expected_hash.as_str(), None),
        (
            "fetch-mismatch",
            "payload",
            "0000000000000000000000000000000000000000000000000000000000000000",
            Some("hash mismatch"),
        ),
        (
            "fetch-failure",
            "missing",
            expected_hash.as_str(),
            Some("404"),
        ),
    ] {
        let expression = format!(
            "derivation {{ name = \"{name}\"; system = \"builtin\"; builder = \"builtin:fetchurl\"; url = \"http://{address}/{route}\"; outputHashMode = \"flat\"; outputHashAlgo = \"sha256\"; outputHash = \"{hash}\"; preferLocalBuild = false; }}"
        );
        let build = instantiate_expression(name, &expression);
        let wire = wire_request(&build);
        let mut reader = nix_worker_protocol::WorkerReader::new(
            wire.as_slice(),
            nix_worker_protocol::ProtocolSessionLimits::new(1024 * 1024, Duration::from_secs(5)),
        );
        let worker = reader.complete_build_derivation().unwrap();
        let targets = [BackendTarget::new(
            "nomad-arm",
            BackendKind::Nomad,
            "aarch64-linux",
            [] as [&str; 0],
        )
        .unwrap()];
        let request = BuildRequest::from_worker_request(&worker, &targets).unwrap();
        assert_eq!(request.system(), "builtin");
        assert_eq!(
            telchar::backend::select_backend(&targets, request.system(), &[])
                .unwrap()
                .system(),
            "aarch64-linux"
        );
        assert_eq!(BuildSpecification::from(&request), build);
        let output = PathBuf::from(String::from_utf8(build.outputs[0].path.clone()).unwrap());
        worker_build_result(build.clone(), &uri, failure);
        if failure.is_none() {
            worker_build_outcome(build, &uri, None, BuildOutcome::AlreadyValid);
        }
        let mut store = telchar::store::daemon::GatewayStoreConnection::connect(
            &GatewayStoreEndpoint::parse(&uri).unwrap(),
        )
        .unwrap();
        assert_eq!(
            store
                .query_path_info(output.as_os_str().as_encoded_bytes())
                .unwrap()
                .is_some(),
            failure.is_none()
        );
        if failure.is_none() {
            assert_eq!(fs::read(output).unwrap(), b"deterministic builtin fetch\n");
        }
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let requests = server.join().unwrap();
    assert!(
        requests
            .iter()
            .any(|request| request == "GET /payload HTTP/1.1"),
        "{requests:?}"
    );
    assert!(
        requests
            .iter()
            .any(|request| request == "GET /missing HTTP/1.1"),
        "{requests:?}"
    );
}

#[test]
fn assigned_builds_do_not_delegate_and_ordinary_connections_retain_builders() {
    let Some(root) = std::env::var_os("TELCHAR_EXECUTION_ROOT") else {
        let output = Command::new("bash")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../scripts/test-execution-store.sh"
            ))
            .arg(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "assigned_builds_do_not_delegate_and_ordinary_connections_retain_builders",
                "--test-threads=1",
            ])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
        return;
    };
    let root = PathBuf::from(root);
    let marker = root.join("remote-attempts");
    let hook = root.join("build-hook");
    let python = command(&["python3", "-c", "import sys; print(sys.executable)"]);
    fs::write(
        &hook,
        format!(
            r#"#!{python}
import struct, sys
from pathlib import Path
stream = sys.stdin.buffer
def number():
    return struct.unpack('<Q', stream.read(8))[0]
def string():
    size = number()
    data = stream.read(size)
    stream.read((-size) % 8)
    return data.decode()
settings = {{}}
while number():
    key = string()
    settings[key] = string()
request = string()
assert request == 'try'
if settings['builders']:
    with Path({marker:?}).open('a') as output:
        output.write('attempt\n')
print('# decline-permanently', file=sys.stderr, flush=True)
"#,
            marker = marker.to_str().unwrap()
        ),
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o700)).unwrap();
    let publication_marker = root.join("published-builds");
    let publication_hook = root.join("publication-hook");
    fs::write(
        &publication_hook,
        format!(
            "#!/bin/sh\nprintf 'published\\n' >> {}\n",
            publication_marker.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&publication_hook, fs::Permissions::from_mode(0o700)).unwrap();
    let config = format!(
        "{}\nmax-jobs = 1\nbuilders = ssh-ng://fixture {}\nbuild-hook = {}\npost-build-hook = {}\n",
        std::env::var("NIX_CONFIG").unwrap(),
        command(&[
            "nix-instantiate",
            "--eval",
            "--raw",
            "--expr",
            "builtins.currentSystem"
        ]),
        hook.display(),
        publication_hook.display()
    );
    command(&["nix-store", "--store", "local", "--init"]);
    let log = root.join("daemon.log");
    let child = Command::new("nix-daemon")
        .env("NIX_CONFIG", &config)
        .stdout(Stdio::null())
        .stderr(fs::File::create(&log).unwrap())
        .spawn()
        .unwrap();
    let _daemon = Daemon(child, log);
    let socket = PathBuf::from(std::env::var_os("NIX_DAEMON_SOCKET_PATH").unwrap());
    let deadline = Instant::now() + Duration::from_secs(5);
    while !socket.exists() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    let uri = format!("unix://{}", socket.display());
    let endpoint = GatewayStoreEndpoint::parse(&uri).unwrap();
    ordinary_build(&instantiate("ordinary-before"), &socket);
    assert_eq!(fs::read_to_string(&marker).unwrap(), "attempt\n");
    for backend in ["local", "ssh", "worker"] {
        let build = instantiate(backend);
        let output = PathBuf::from(String::from_utf8(build.outputs[0].path.clone()).unwrap());
        assert!(!output.exists());
        match backend {
            "local" => {
                let request = admit(&build, BackendKind::Local);
                GatewayStoreExecutor::new(endpoint.clone())
                    .execute(
                        &BuildExecution::new("local", &request, Duration::from_secs(10)).unwrap(),
                    )
                    .unwrap();
            }
            "ssh" => {
                let identity = root.join("identity");
                fs::write(&identity, "fixture identity").unwrap();
                fs::set_permissions(&identity, fs::Permissions::from_mode(0o600)).unwrap();
                let hosts = root.join("known-hosts");
                fs::write(&hosts, "fixture ssh-ed25519 AAAA\n").unwrap();
                let transport = root.join("ssh-transport");
                fs::write(
                    &transport,
                    format!(
                        "#!/bin/sh\nexport NIX_REMOTE=local\nexport NIX_CONFIG='{}'\nexec nix-daemon --stdio\n", config
                    ),
                )
                .unwrap();
                fs::set_permissions(&transport, fs::Permissions::from_mode(0o700)).unwrap();
                let path = root.join("telchar.toml");
                fs::write(&path, format!("route_trivial_local = false\n[[backends.ssh]]\nssh_user = \"builder\"\nidentity_file = \"{}\"\nknown_hosts_file = \"{}\"\nssh_program = \"{}\"\n[backends.ssh.pool]\nsource = \"static\"\n[backends.ssh.pool.fixture]\naddress = \"fixture\"\n", identity.display(), hosts.display(), transport.display())).unwrap();
                let config = ServiceConfig::load_with_environment(&path, |_| None).unwrap();
                let request = admit(&build, BackendKind::StaticSsh);
                let mut logs = Vec::new();
                let result = StaticSshBackend::new(
                    config.static_ssh_backends()[0].clone(),
                    endpoint.clone(),
                    telchar::service::transfer_limits::ObjectAdmissionState::new(
                        &Default::default(),
                    ),
                )
                .execute_with_logs(
                    &BuildExecution::new("ssh", &request, Duration::from_secs(10)).unwrap(),
                    &mut |chunk| {
                        logs.extend_from_slice(chunk);
                        Ok(())
                    },
                    &mut || Ok(false),
                );
                assert!(
                    result.is_ok(),
                    "{result:?}; {}",
                    String::from_utf8_lossy(&logs)
                );
            }
            "worker" => worker_build(build, &uri),
            _ => unreachable!(),
        }
        assert_eq!(fs::read(output).unwrap(), b"terminal");
        assert_eq!(
            fs::read_to_string(&marker).unwrap(),
            "attempt\n",
            "{backend} delegated"
        );
        assert_eq!(
            fs::read_to_string(&publication_marker).unwrap(),
            "published\n",
            "{backend} published through the daemon hook"
        );
    }
    for backend in ["local", "ssh", "worker"] {
        let name = format!("{backend}-exit-three");
        let build = instantiate_expression(
            &name,
            &format!(
                r#"derivation {{ name = "{name}"; system = builtins.currentSystem; builder = "/bin/sh"; args = [ "-c" "echo telchar-exit-three >&2; exit 3" ]; }}"#,
            ),
        );
        if backend == "worker" {
            worker_build_result(build, &uri, Some("exit code 3"));
            continue;
        }
        let kind = if backend == "local" {
            BackendKind::Local
        } else {
            BackendKind::StaticSsh
        };
        let request = admit(&build, kind);
        let mut executor: Box<dyn BuildBackend> = if backend == "local" {
            Box::new(GatewayStoreExecutor::new(endpoint.clone()))
        } else {
            let config =
                ServiceConfig::load_with_environment(&root.join("telchar.toml"), |_| None).unwrap();
            Box::new(StaticSshBackend::new(
                config.static_ssh_backends()[0].clone(),
                endpoint.clone(),
                telchar::service::transfer_limits::ObjectAdmissionState::new(&Default::default()),
            ))
        };
        let mut logs = Vec::new();
        let result = executor
            .execute_with_logs(
                &BuildExecution::new(&name, &request, Duration::from_secs(10)).unwrap(),
                &mut |chunk| {
                    logs.extend_from_slice(chunk);
                    Ok(())
                },
                &mut || Ok(false),
            )
            .unwrap();
        let failure = result.failure().unwrap();
        assert_eq!(failure.status, 3);
        assert!(
            failure.message.contains("exit code 3"),
            "{}",
            failure.message
        );
        assert!(String::from_utf8_lossy(&logs).contains("telchar-exit-three"));
        assert!(result.outputs().is_empty());
    }
    ordinary_build(&instantiate("ordinary-after"), &socket);
    assert_eq!(fs::read_to_string(&marker).unwrap(), "attempt\nattempt\n");
    assert_eq!(
        fs::read_to_string(&publication_marker).unwrap(),
        "published\npublished\n"
    );
}

#[test]
fn force_off_prepares_cold_cached_inputs_but_executes_cached_outputs() {
    use telchar::service::config::OutputSubstitution;
    let Some(root) = std::env::var_os("TELCHAR_EXECUTION_ROOT") else {
        let output = Command::new("bash")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../scripts/test-execution-store.sh"
            ))
            .arg(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "force_off_prepares_cold_cached_inputs_but_executes_cached_outputs",
                "--test-threads=1",
                "--nocapture",
            ])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
        return;
    };
    let root = PathBuf::from(root);
    command(&["nix-store", "--store", "local", "--init"]);
    let input_file = root.join("cold-input");
    fs::write(&input_file, b"input-from-cache").unwrap();
    let input = command(&[
        "nix-store",
        "--store",
        "local",
        "--add",
        input_file.to_str().unwrap(),
    ]);
    let mut builds = Vec::new();
    for backend in ["local", "ssh", "worker"] {
        let name = format!("policy-{backend}");
        let expression = format!(
            r#"derivation {{ name = "{name}"; system = builtins.currentSystem; builder = "/bin/sh"; allowSubstitutes = false; input = builtins.storePath "{input}"; args = [ "-c" "printf executed > $out" ]; }}"#
        );
        let build = instantiate_expression(&name, &expression);
        // Seed the exact target in a reachable cache; result status must still be Built.
        let seeded = Command::new("nix-store")
            .args([
                "--store",
                "local",
                "--realise",
                std::str::from_utf8(&build.derivation_path).unwrap(),
                "--option",
                "max-jobs",
                "1",
                "--option",
                "builders",
                "",
            ])
            .output()
            .unwrap();
        assert!(seeded.status.success(), "{seeded:?}");
        builds.push(build);
    }
    let cache = root.join("cache");
    fs::create_dir(&cache).unwrap();
    let cache_uri = format!("file://{}", cache.display());
    let mut copy = Command::new("nix");
    copy.args([
        "--extra-experimental-features",
        "nix-command",
        "copy",
        "--from",
        "local",
        "--to",
        &cache_uri,
        &input,
    ]);
    for build in &builds {
        copy.arg(std::str::from_utf8(&build.outputs[0].path).unwrap());
    }
    let copied = copy.output().unwrap();
    assert!(copied.status.success(), "{copied:?}");
    // Release each fixture root, then its seeded output before its derivation:
    // Nix's keep-derivations policy can retain a drv while its output is valid.
    // The executor receives the admitted BasicDerivation, not a remote drv read.
    for build in &builds {
        let name = build
            .environment
            .iter()
            .find(|(name, _)| name == b"name")
            .unwrap()
            .1
            .clone();
        fs::remove_file(root.join(std::str::from_utf8(&name).unwrap())).unwrap();
        let deleted = Command::new("nix-store")
            .args([
                "--store",
                "local",
                "--delete",
                std::str::from_utf8(&build.outputs[0].path).unwrap(),
            ])
            .output()
            .unwrap();
        assert!(deleted.status.success(), "{deleted:?}");
        assert!(!Path::new(std::str::from_utf8(&build.outputs[0].path).unwrap()).exists());
        let deleted = Command::new("nix-store")
            .args([
                "--store",
                "local",
                "--delete",
                std::str::from_utf8(&build.derivation_path).unwrap(),
            ])
            .output()
            .unwrap();
        assert!(deleted.status.success(), "{deleted:?}");
        assert!(!Path::new(std::str::from_utf8(&build.derivation_path).unwrap()).exists());
    }
    let config = format!(
        "{}\nmax-jobs = 1\nsubstituters = {cache_uri}\nrequire-sigs = false\n",
        std::env::var("NIX_CONFIG").unwrap()
    );
    let log = root.join("daemon.log");
    let child = Command::new("nix-daemon")
        .env("NIX_CONFIG", &config)
        .stdout(Stdio::null())
        .stderr(fs::File::create(&log).unwrap())
        .spawn()
        .unwrap();
    let _daemon = Daemon(child, log);
    let socket = PathBuf::from(std::env::var_os("NIX_DAEMON_SOCKET_PATH").unwrap());
    let deadline = Instant::now() + Duration::from_secs(5);
    while !socket.exists() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    let uri = format!("unix://{}", socket.display());
    let endpoint = GatewayStoreEndpoint::parse(&uri).unwrap();
    for (backend, mut build) in ["local", "ssh", "worker"].into_iter().zip(builds) {
        let output = std::str::from_utf8(&build.outputs[0].path)
            .unwrap()
            .to_owned();
        let mut closure_backend =
            telchar::store::closure::GatewayStoreClosureBackend::new(endpoint.clone());
        let retained = telchar::store::closure::StoreClosureBackend::input_closure(
            &mut closure_backend,
            &build.input_sources,
        )
        .unwrap();
        // All fixture drv roots and registrations are gone before cooling the input.
        let delete = Command::new("nix-store")
            .args(["--store", "local", "--delete", &input])
            .output()
            .unwrap();
        assert!(delete.status.success(), "{delete:?}");
        assert!(!Path::new(&input).exists());
        assert!(!Path::new(&output).exists());
        build.output_substitution = OutputSubstitution::ForceOff;
        // A late missing input on the build-only connection fails even though its
        // narinfo is reachable: no implicit EnsurePath or substitute re-enable.
        let outputs = build
            .outputs
            .iter()
            .map(|out| BuildDerivationOutputRequest {
                name: &out.name,
                path: &out.path,
                hash_algorithm: &out.hash_algorithm,
                hash: &out.hash,
            })
            .collect::<Vec<_>>();
        let wire = BuildDerivationClientRequest {
            drv_path: &build.derivation_path,
            outputs: &outputs,
            input_sources: &build.input_sources,
            platform: build.system.as_bytes(),
            builder: &build.builder,
            arguments: &build.arguments,
            environment: &build.environment,
        };
        let error = telchar::store::daemon::GatewayStoreConnection::connect_for_build(&endpoint)
            .unwrap()
            .build_derivation_with_policy(&wire, OutputSubstitution::ForceOff, &mut |_| Ok(()))
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        assert!(!Path::new(&input).exists());
        if backend == "worker" {
            // Input-source=substituters runs on a separate connection, before force_off.
            worker_build_outcome(build.clone(), &uri, None, BuildOutcome::Built);
            for (policy, expected) in [
                (OutputSubstitution::ForceOn, BuildOutcome::AlreadyValid),
                (OutputSubstitution::Passthru, BuildOutcome::Built),
            ] {
                let deleted = Command::new("nix-store")
                    .args(["--store", "local", "--delete", &output])
                    .output()
                    .unwrap();
                assert!(deleted.status.success(), "{deleted:?}");
                build.output_substitution = policy;
                worker_build_outcome(build.clone(), &uri, None, expected);
            }
        } else {
            let kind = if backend == "local" {
                BackendKind::Local
            } else {
                BackendKind::StaticSsh
            };
            let request = admit(&build, kind);
            let mut execution =
                BuildExecution::new(backend, &request, Duration::from_secs(20)).unwrap();
            execution.set_output_substitution(OutputSubstitution::ForceOff);
            execution.set_input_closure(retained).unwrap();
            let mut executor: Box<dyn BuildBackend> = if backend == "local" {
                Box::new(GatewayStoreExecutor::new(endpoint.clone()))
            } else {
                let identity = root.join("identity");
                fs::write(&identity, "fixture").unwrap();
                fs::set_permissions(&identity, fs::Permissions::from_mode(0o600)).unwrap();
                let hosts = root.join("known-hosts");
                fs::write(&hosts, "fixture ssh-ed25519 AAAA\n").unwrap();
                let transport = root.join("ssh-transport");
                fs::write(&transport,format!("#!/bin/sh\nexport NIX_REMOTE=local\nexport NIX_CONFIG='{config}'\nexec nix-daemon --stdio\n")).unwrap();
                fs::set_permissions(&transport, fs::Permissions::from_mode(0o700)).unwrap();
                let path = root.join("policy.toml");
                fs::write(&path,format!("route_trivial_local = false\n[[backends.ssh]]\nssh_user='builder'\nidentity_file='{}'\nknown_hosts_file='{}'\nssh_program='{}'\ninput_source='substituters'\n[backends.ssh.pool]\nsource='static'\n[backends.ssh.pool.fixture]\naddress='fixture'\n",identity.display(),hosts.display(),transport.display())).unwrap();
                let config = ServiceConfig::load_with_environment(&path, |_| None).unwrap();
                Box::new(StaticSshBackend::new(
                    config.static_ssh_backends()[0].clone(),
                    endpoint.clone(),
                    telchar::service::transfer_limits::ObjectAdmissionState::new(
                        &Default::default(),
                    ),
                ))
            };
            let result = executor.execute(&execution).unwrap();
            assert_eq!(result.status(), telchar::backend::BuildStatus::Built);
            drop(executor);
            for (policy, expected) in [
                (
                    OutputSubstitution::ForceOn,
                    telchar::backend::BuildStatus::AlreadyValid,
                ),
                (
                    OutputSubstitution::Passthru,
                    telchar::backend::BuildStatus::Built,
                ),
            ] {
                let deleted = Command::new("nix-store")
                    .args(["--store", "local", "--delete", &output])
                    .output()
                    .unwrap();
                assert!(deleted.status.success(), "{deleted:?}");
                execution.set_output_substitution(policy);
                let mut executor: Box<dyn BuildBackend> = if backend == "local" {
                    Box::new(GatewayStoreExecutor::new(endpoint.clone()))
                } else {
                    let config =
                        ServiceConfig::load_with_environment(&root.join("policy.toml"), |_| None)
                            .unwrap();
                    Box::new(StaticSshBackend::new(
                        config.static_ssh_backends()[0].clone(),
                        endpoint.clone(),
                        telchar::service::transfer_limits::ObjectAdmissionState::new(
                            &Default::default(),
                        ),
                    ))
                };
                assert_eq!(
                    executor.execute(&execution).unwrap().status(),
                    expected,
                    "{backend} {policy:?}"
                );
            }
        }
        assert!(
            Path::new(&input).exists(),
            "{backend} failed to prepare cold cached input"
        );
        assert_eq!(fs::read(output).unwrap(), b"executed");
    }
}
