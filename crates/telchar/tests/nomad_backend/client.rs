//! Tests Nomad client.

use super::*;

#[test]
fn preserves_nomad_request_failure_causes() {
    use std::error::Error;

    for (status, body, operation, expected) in [
        (503, "{}", "submit", "503"),
        (200, "{", "submit", "EOF"),
        (503, "{}", "status", "503"),
        (200, "{", "status", "EOF"),
    ] {
        let root = fixture_root();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let config = load_nomad_config(&root, &endpoint, None);
        let job_id = deterministic_job_name(&config, b"shared-build-key");
        let server = thread::spawn(move || {
            let (mut request, _) = listener.accept().unwrap();
            if operation == "submit" {
                let _ = read_http_request_with_body(&mut request);
            } else {
                let _ = read_http_request(&mut request);
            }
            write_json_response(&mut request, status, body);
        });
        let client = NomadClient::new(config).unwrap();
        let error = if operation == "submit" {
            client.submit(b"shared-build-key").unwrap_err()
        } else {
            client.status(&job_id).unwrap_err()
        };
        server.join().unwrap();
        assert!(error.to_string().contains(expected), "{operation}: {error}");
        assert!(error.source().is_some(), "missing source: {error}");
        fs::remove_dir_all(root).unwrap();
    }
}

#[derive(Clone, Default)]
struct SubmissionEvents(Arc<std::sync::Mutex<Vec<String>>>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for SubmissionEvents {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        #[derive(Default)]
        struct Fields(String);
        impl tracing::field::Visit for Fields {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                use std::fmt::Write;
                write!(&mut self.0, " {}={value:?}", field.name()).unwrap();
            }
        }
        let mut fields = Fields::default();
        event.record(&mut fields);
        self.0.lock().unwrap().push(fields.0);
    }
}

#[test]
fn submission_http_failure_retains_operator_diagnostic_and_context() {
    use tracing_subscriber::prelude::*;

    let root = fixture_root();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let config = load_nomad_config(&root, &endpoint, None);
    let job_id = deterministic_job_name(&config, b"shared-build-key");
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let request = read_http_request_with_body(&mut stream);
        assert!(request.starts_with("POST /v1/jobs?namespace=telchar HTTP/1.1\r\n"));
        write_json_response(&mut stream, 500, "leadership lost while committing log");
    });
    let captured = SubmissionEvents::default();
    let dispatch = tracing::Dispatch::new(tracing_subscriber::registry().with(captured.clone()));
    let error = tracing::dispatcher::with_default(&dispatch, || {
        NomadClient::new(config)
            .unwrap()
            .submit(b"shared-build-key")
            .unwrap_err()
    });
    server.join().unwrap();
    assert!(error.to_string().contains("500"), "{error}");
    assert!(
        !format!("{error:?}").contains("leadership lost"),
        "body is operator-only"
    );
    let events = captured.0.lock().unwrap();
    let warning = events
        .iter()
        .find(|fields| fields.contains("nomad.operation.failed"))
        .expect("submission emits an operator warning");
    for expected in [
        "leadership lost while committing log",
        "Nomad job submission failed",
        "500",
        &job_id,
        "namespace=\"telchar\"",
    ] {
        assert!(warning.contains(expected), "missing {expected}: {warning}");
    }
    fs::remove_dir_all(root).unwrap();
}

fn capture_submission_failure(
    body: &[u8],
    declared_length: usize,
    hold_open: bool,
) -> (std::io::Error, String, Duration) {
    use tracing_subscriber::prelude::*;

    let root = fixture_root();
    let token_path = root.join("nomad.token");
    fs::write(&token_path, "fixture-private-token").unwrap();
    fs::set_permissions(&token_path, fs::Permissions::from_mode(0o600)).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!(
        "http://fixture-user:fixture-password@{}/?private=fixture-url-secret",
        listener.local_addr().unwrap()
    );
    load_service_config(&root, &endpoint, Some(&token_path));
    let config_path = root.join("client.toml");
    let config = fs::read_to_string(&config_path).unwrap()
        .replace("runtime_limit_seconds = 60", "runtime_limit_seconds = 1")
        .replace("[backends.nomad.nomad-test.resources]", "[backends.nomad.nomad-test.environment]\nPRIVATE_VALUE = \"fixture-private-environment\"\n\n[backends.nomad.nomad-test.resources]");
    fs::write(&config_path, config).unwrap();
    let config = ServiceConfig::load_with_environment(&config_path, |_| None)
        .unwrap()
        .nomad_backends()[0]
        .clone();
    let (release, wait) = std::sync::mpsc::channel();
    let body = body.to_vec();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let request = read_http_request_with_body(&mut stream);
        assert!(request.contains("fixture-private-environment"));
        write!(stream, "HTTP/1.1 500 Internal Server Error\r\nContent-Length: {declared_length}\r\nConnection: close\r\n\r\n").unwrap();
        stream.write_all(&body).unwrap();
        if hold_open {
            wait.recv_timeout(Duration::from_secs(5))
                .expect("client finishes without reading the whole body");
        }
    });
    let captured = SubmissionEvents::default();
    let dispatch = tracing::Dispatch::new(tracing_subscriber::registry().with(captured.clone()));
    let started = Instant::now();
    let error = tracing::dispatcher::with_default(&dispatch, || {
        NomadClient::new(config)
            .unwrap()
            .submit(b"shared-build-key")
            .unwrap_err()
    });
    let elapsed = started.elapsed();
    let _ = release.send(());
    server.join().unwrap();
    let events = captured.0.lock().unwrap().join("\n");
    assert!(error.to_string().contains("500"), "{error}");
    assert!(events.contains("http_status=500"), "{events}");
    assert!(events.contains("Nomad job submission failed"), "{events}");
    for secret in [
        "fixture-user",
        "fixture-password",
        "fixture-url-secret",
        "http://",
    ] {
        assert!(!events.contains(secret), "{events}");
        assert!(!format!("{error:?}").contains(secret), "{error:?}");
    }
    fs::remove_dir_all(root).unwrap();
    (error, events, elapsed)
}

#[test]
fn submission_http_failure_redacts_encoded_endpoint_authentication() {
    use base64::engine::general_purpose::STANDARD;
    use tracing_subscriber::prelude::*;

    for (userinfo, username, password) in [
        (
            "fixture%2Buser:s3cr%40t-value",
            "fixture+user",
            "s3cr@t-value",
        ),
        ("fixture%2Buser:invalid%FF-password", "fixture+user", ""),
    ] {
        let root = fixture_root();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{userinfo}@{}", listener.local_addr().unwrap());
        let config = load_nomad_config(&root, &endpoint, None);
        let authentication = STANDARD.encode(format!("{username}:{password}"));
        let body = format!(
            "node is not the leader; {username} {password} {userinfo} Basic {authentication}"
        );
        let secrets = [
            username.to_owned(),
            password.to_owned(),
            userinfo.to_owned(),
            authentication.clone(),
        ];
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let request = read_http_request_with_body(&mut stream);
            let expected = format!("authorization: Basic {authentication}");
            assert!(
                request.lines().any(|line| line == expected),
                "actual Basic authentication must use reqwest's decoded authority"
            );
            write_json_response(&mut stream, 500, &body);
        });
        let captured = SubmissionEvents::default();
        let dispatch =
            tracing::Dispatch::new(tracing_subscriber::registry().with(captured.clone()));
        let error = tracing::dispatcher::with_default(&dispatch, || {
            NomadClient::new(config)
                .unwrap()
                .submit(b"shared-build-key")
                .unwrap_err()
        });
        server.join().unwrap();
        let events = captured.0.lock().unwrap().join("\n");
        assert!(
            events.contains("node is not the leader"),
            "upstream cause must survive redaction"
        );
        assert!(events.contains("http_status=500"));
        for secret in secrets.iter().filter(|secret| !secret.is_empty()) {
            assert!(
                !events.contains(secret),
                "known endpoint authentication must not enter operator diagnostics"
            );
            assert!(
                !format!("{error:?}").contains(secret),
                "known endpoint authentication must not enter propagated errors"
            );
        }
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn submission_http_failure_retains_plain_nomad_messages() {
    for body in [
        "node is not the leader",
        "job validation failed: constraint operand is invalid",
    ] {
        let (error, events, _) = capture_submission_failure(body.as_bytes(), body.len(), false);
        assert!(events.contains(body), "{events}");
        assert!(
            !format!("{error:?}").contains(body),
            "body remains operator-only"
        );
    }
}

#[test]
fn submission_http_failure_bounds_read_and_redacts_secret_at_boundary() {
    let mut body = "x".repeat(2048 - "fixture-private-".len());
    body.push_str("fixture-private-token");
    let (error, events, elapsed) = capture_submission_failure(body.as_bytes(), 1_000_000, true);
    assert!(events.contains("response_truncated=true"), "{events}");
    assert!(events.contains("[redacted]"), "{events}");
    assert!(!events.contains("fixture-private-"), "{events}");
    assert!(!format!("{error:?}").contains("xxxx"));
    assert!(
        !events.contains("response body unavailable"),
        "must stop at byte bound, not timeout: {events}"
    );
    assert!(elapsed < Duration::from_secs(4), "{elapsed:?}");
}

#[test]
fn submission_http_failure_redacts_request_values_and_escapes_controls() {
    let body = b"node is not the leader\n\x1b[31m\0 fixture-private-token fixture-private-environment /bin/true %2Fbin%2Ftrue fixture-user fixture-password fixture-url-secret";
    let (error, events, _) = capture_submission_failure(body, body.len(), false);
    assert!(events.contains("node is not the leader"), "{events}");
    assert!(events.contains("[redacted]"), "{events}");
    assert!(!events.contains("fixture-private"), "{events}");
    assert!(!events.contains("/bin/true"), "{events}");
    assert!(!events.contains("%2Fbin%2Ftrue"), "{events}");
    assert!(
        !events.contains('\x1b') && !events.contains('\0'),
        "{events}"
    );
    assert!(!format!("{error:?}").contains("node is not the leader"));
}

#[test]
fn submission_http_failure_preserves_status_for_binary_and_unreadable_bodies() {
    for (body, declared_length, hold_open, expected) in [
        (
            b"\xff\0".as_slice(),
            2,
            false,
            "non-UTF-8 response body omitted",
        ),
        (b"".as_slice(), 0, false, "empty response body"),
        (
            b"partial private response".as_slice(),
            100,
            false,
            "response body unavailable",
        ),
        (b"".as_slice(), 100, true, "response body unavailable"),
    ] {
        let (error, events, elapsed) = capture_submission_failure(body, declared_length, hold_open);
        assert!(events.contains(expected), "{events}");
        assert!(!events.contains("partial private response"), "{events}");
        assert!(!format!("{error:?}").contains(expected));
        assert!(elapsed < Duration::from_secs(4), "{elapsed:?}");
    }
}

#[test]
fn submits_one_deterministic_job_with_operator_authentication() {
    let token_root = fixture_root();
    let token_path = token_root.join("nomad.token");
    fs::write(&token_path, "fixture-token\n").expect("token writes");
    fs::set_permissions(&token_path, fs::Permissions::from_mode(0o600))
        .expect("token permissions set");
    let listener = TcpListener::bind("127.0.0.1:0").expect("HTTP fixture binds");
    let endpoint = format!(
        "http://{}",
        listener.local_addr().expect("fixture address reads")
    );
    let server = thread::spawn(move || {
        let mut stream = listener.accept().expect("request accepts").0;
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("read timeout sets");
        let mut request = Vec::new();
        let mut buffer = [0_u8; 4096];
        loop {
            let count = stream.read(&mut buffer).expect("request reads");
            assert!(count > 0, "request ended before body");
            request.extend_from_slice(&buffer[..count]);
            if let Some(header_end) = request.windows(4).position(|part| part == b"\r\n\r\n") {
                let headers =
                    std::str::from_utf8(&request[..header_end]).expect("headers are UTF-8");
                let length = headers
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length: ")
                            .map(str::to_owned)
                    })
                    .expect("content length is present")
                    .parse::<usize>()
                    .expect("content length parses");
                if request.len() >= header_end + 4 + length {
                    break;
                }
            }
        }
        let request = String::from_utf8(request).expect("request is UTF-8");
        assert!(request.starts_with("POST /v1/jobs?namespace=telchar HTTP/1.1\r\n"));
        assert!(request.contains("x-nomad-token: fixture-token\r\n"));
        assert!(request.contains("\"ID\":\"telchar-test-"));
        assert!(request.contains("\"Driver\":\"raw_exec\""));
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 39\r\nConnection: close\r\n\r\n{\"EvalID\":\"evaluation-1\",\"Warnings\":\"\"}")
            .expect("response writes");
    });
    let config = load_nomad_config(&token_root, &endpoint, Some(&token_path));
    let client = NomadClient::new(config.clone()).expect("Nomad client constructs");
    let submission = client
        .submit(b"shared-build-key")
        .expect("Nomad job submits");
    assert_eq!(
        submission.job_id(),
        deterministic_job_name(&config, b"shared-build-key")
    );
    assert_eq!(submission.evaluation_id(), "evaluation-1");
    server.join().expect("HTTP fixture joins");
    fs::remove_dir_all(token_root).expect("fixture removes");
}

#[test]
fn submits_distinct_job_identity_for_each_attempt() {
    let root = fixture_root();
    let listener = TcpListener::bind("127.0.0.1:0").expect("HTTP fixture binds");
    let endpoint = format!(
        "http://{}",
        listener.local_addr().expect("fixture address reads")
    );
    let server = thread::spawn(move || {
        for expected_ordinal in [1, 2] {
            let mut stream = listener.accept().expect("request accepts").0;
            let request = read_http_request_with_body(&mut stream);
            assert!(request.contains(&format!("-{expected_ordinal}\"")));
            write_json_response(&mut stream, 200, r#"{"EvalID":"evaluation-1"}"#);
        }
    });
    let config = load_nomad_config(&root, &endpoint, None);
    let client = NomadClient::new(config.clone()).expect("Nomad client constructs");

    let first = client
        .submit_for_attempt(b"shared-build-key", 1)
        .expect("initial attempt submits");
    let second = client
        .submit_for_attempt(b"shared-build-key", 2)
        .expect("retry attempt submits");

    assert_eq!(
        first.job_id(),
        deterministic_job_name(&config, b"shared-build-key")
    );
    assert_eq!(
        second.job_id(),
        telchar::nomad::backend::deterministic_job_name_for_attempt(
            &config,
            b"shared-build-key",
            2,
        )
        .expect("retry identity derives")
    );
    assert_ne!(first.job_id(), second.job_id());
    server.join().expect("HTTP fixture joins");
    fs::remove_dir_all(root).expect("fixture removes");
}

#[test]
fn rejects_invalid_configured_tls_material() {
    let root = fixture_root();
    let ca_path = root.join("ca.pem");
    fs::write(&ca_path, "not a certificate\n").expect("CA writes");
    fs::set_permissions(&ca_path, fs::Permissions::from_mode(0o644)).expect("CA permissions set");
    let config_path = root.join("tls.toml");
    fs::write(
        &config_path,
        format!(
            r#"route_trivial_local = false

[[backends.nomad]]
[backends.nomad.nomad-tls]
system = "x86_64-linux"
maximum_concurrent_builds = 1
endpoint = "https://nomad.example:4646"
namespace = "telchar"
ca_certificate_file = {:?}
driver = "raw_exec"
job_name_scope = "telchar-test"
poll_interval_seconds = 1
runtime_limit_seconds = 60
transfer_endpoint = "wss://telchar.example:7443"

[backends.nomad.nomad-tls.transfer_authentication]
mode = "workload-identity"
issuer = "https://nomad.example:4646"
jwks_url = "https://nomad.example:4646/.well-known/jwks.json"
audience = "telchar-transfer"

[backends.nomad.nomad-tls.store]
mode = "daemon"
uri = "unix:///nix/var/nix/daemon-socket/socket"

[backends.nomad.nomad-tls.transfer_limits]
maximum_manifest_paths = 1024
maximum_manifest_bytes = 1048576
maximum_input_nar_bytes = 1073741824
maximum_total_input_bytes = 8589934592
maximum_output_nar_bytes = 1073741824
maximum_total_output_bytes = 8589934592
maximum_frame_metadata_bytes = 65536
stream_buffer_bytes = 262144
maximum_live_log_chunk_bytes = 65536
live_log_queue_bytes = 1048576
transfer_idle_timeout_seconds = 30
setup_timeout_seconds = 300
output_collection_timeout_seconds = 300
maximum_connection_lifetime_seconds = 3600
authentication_lifetime_seconds = 300
clock_skew_seconds = 30
nonce_retention_seconds = 600
reconnect_timeout_seconds = 30
maximum_diagnostic_bytes = 65536

[backends.nomad.nomad-tls.resources]
cpu_mhz = 1000
memory_mb = 512
disk_mb = 1024

[backends.nomad.nomad-tls.driver_config]
command = "/bin/true"
"#,
            ca_path
        ),
    )
    .expect("configuration writes");
    fs::set_permissions(&config_path, fs::Permissions::from_mode(0o600))
        .expect("configuration permissions set");
    let config = ServiceConfig::load_with_environment(&config_path, |_| None)
        .expect("configuration loads")
        .nomad_backends()[0]
        .clone();
    let error = NomadClient::new(config).err().expect("invalid CA rejects");
    assert_eq!(error.to_string(), "Nomad client configuration failed");
    fs::remove_dir_all(root).expect("fixture removes");
}

#[test]
fn maps_allocation_terminal_states_and_missing_jobs() {
    for (status, expected) in [
        ("pending", NomadExecutionState::Placed),
        ("running", NomadExecutionState::Placed),
        ("complete", NomadExecutionState::Succeeded),
        ("failed", NomadExecutionState::Failed),
        ("lost", NomadExecutionState::Failed),
    ] {
        let root = fixture_root();
        let listener = TcpListener::bind("127.0.0.1:0").expect("HTTP fixture binds");
        let endpoint = format!(
            "http://{}",
            listener.local_addr().expect("fixture address reads")
        );
        let config = load_nomad_config(&root, &endpoint, None);
        let job_id = deterministic_job_name(&config, b"shared-build-key");
        let expected_job_id = job_id.clone();
        let server = thread::spawn(move || {
            let (mut job_request, _) = listener.accept().expect("job request accepts");
            let _ = read_http_request(&mut job_request);
            write_json_response(
                &mut job_request,
                200,
                &format!(
                    r#"{{"ID":"{expected_job_id}","Namespace":"telchar","Type":"batch","Meta":{{"telchar_backend":"nomad-test","telchar_system":"x86_64-linux"}}}}"#
                ),
            );
            let (mut allocations_request, _) =
                listener.accept().expect("allocations request accepts");
            let _ = read_http_request(&mut allocations_request);
            write_json_response(
                &mut allocations_request,
                200,
                &format!(r#"[{{"ID":"allocation-1","ClientStatus":"{status}"}}]"#),
            );
        });
        let client = NomadClient::new(config).expect("Nomad client constructs");
        assert_eq!(client.status(&job_id).expect("status reads"), expected);
        server.join().expect("HTTP fixture joins");
        fs::remove_dir_all(root).expect("fixture removes");
    }

    let root = fixture_root();
    let listener = TcpListener::bind("127.0.0.1:0").expect("HTTP fixture binds");
    let endpoint = format!(
        "http://{}",
        listener.local_addr().expect("fixture address reads")
    );
    let config = load_nomad_config(&root, &endpoint, None);
    let job_id = deterministic_job_name(&config, b"shared-build-key");
    let expected_job_id = job_id.clone();
    let server = thread::spawn(move || {
        let (mut job_request, _) = listener.accept().expect("job request accepts");
        let _ = read_http_request(&mut job_request);
        write_json_response(
            &mut job_request,
            200,
            &format!(
                r#"{{"ID":"{expected_job_id}","Namespace":"telchar","Type":"batch","Version":1,"Meta":{{"telchar_backend":"nomad-test","telchar_system":"x86_64-linux"}}}}"#
            ),
        );
        let (mut allocations_request, _) = listener.accept().expect("allocations request accepts");
        let _ = read_http_request(&mut allocations_request);
        write_json_response(
            &mut allocations_request,
            200,
            r#"[{"ID":"old-allocation","JobVersion":0,"ClientStatus":"failed"},{"ID":"current-allocation","JobVersion":1,"ClientStatus":"running"}]"#,
        );
    });
    let client = NomadClient::new(config).expect("Nomad client constructs");
    assert_eq!(
        client
            .status(&job_id)
            .expect("current allocation status reads"),
        NomadExecutionState::Placed
    );
    server.join().expect("HTTP fixture joins");
    fs::remove_dir_all(root).expect("fixture removes");

    let root = fixture_root();
    let listener = TcpListener::bind("127.0.0.1:0").expect("HTTP fixture binds");
    let endpoint = format!(
        "http://{}",
        listener.local_addr().expect("fixture address reads")
    );
    let config = load_nomad_config(&root, &endpoint, None);
    let job_id = deterministic_job_name(&config, b"shared-build-key");
    let expected_job_id = job_id.clone();
    let server = thread::spawn(move || {
        let (mut job_request, _) = listener.accept().expect("job request accepts");
        let _ = read_http_request(&mut job_request);
        write_json_response(
            &mut job_request,
            200,
            &format!(
                r#"{{"ID":"{expected_job_id}","Namespace":"telchar","Type":"batch","Meta":{{"telchar_backend":"nomad-test","telchar_system":"x86_64-linux"}}}}"#
            ),
        );
        let (mut allocations_request, _) = listener.accept().expect("allocations request accepts");
        let _ = read_http_request(&mut allocations_request);
        write_json_response(&mut allocations_request, 200, "[]");
    });
    let client = NomadClient::new(config).expect("Nomad client constructs");
    assert_eq!(
        client.status(&job_id).expect("pending status reads"),
        NomadExecutionState::Pending
    );
    server.join().expect("HTTP fixture joins");
    fs::remove_dir_all(root).expect("fixture removes");

    let root = fixture_root();
    let listener = TcpListener::bind("127.0.0.1:0").expect("HTTP fixture binds");
    let endpoint = format!(
        "http://{}",
        listener.local_addr().expect("fixture address reads")
    );
    let config = load_nomad_config(&root, &endpoint, None);
    let job_id = deterministic_job_name(&config, b"shared-build-key");
    let server = thread::spawn(move || {
        let (mut request, _) = listener.accept().expect("job request accepts");
        let _ = read_http_request(&mut request);
        write_json_response(&mut request, 404, r#"{"error":"job not found"}"#);
    });
    let client = NomadClient::new(config).expect("Nomad client constructs");
    assert_eq!(
        client.status(&job_id).expect("missing status reads"),
        NomadExecutionState::Missing
    );
    server.join().expect("HTTP fixture joins");
    fs::remove_dir_all(root).expect("fixture removes");
}

#[test]
fn rejects_foreign_job_at_deterministic_identity() {
    let root = fixture_root();
    let listener = TcpListener::bind("127.0.0.1:0").expect("HTTP fixture binds");
    let endpoint = format!(
        "http://{}",
        listener.local_addr().expect("fixture address reads")
    );
    let config = load_nomad_config(&root, &endpoint, None);
    let job_id = deterministic_job_name(&config, b"shared-build-key");
    let expected_job_id = job_id.clone();
    let server = thread::spawn(move || {
        let (mut request, _) = listener.accept().expect("job request accepts");
        let _ = read_http_request(&mut request);
        write_json_response(
            &mut request,
            200,
            &format!(
                r#"{{"ID":"{expected_job_id}","Namespace":"telchar","Type":"batch","Meta":{{"telchar_backend":"other","telchar_system":"x86_64-linux"}}}}"#
            ),
        );
    });
    let client = NomadClient::new(config).expect("Nomad client constructs");
    let error = client.status(&job_id).expect_err("foreign job rejects");
    assert!(error.to_string().contains("identity mismatch"), "{error}");
    assert!(error.to_string().contains("other"), "{error}");
    server.join().expect("HTTP fixture joins");
    fs::remove_dir_all(root).expect("fixture removes");
}
