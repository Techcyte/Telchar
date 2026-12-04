//! Real HTTP contracts for the production submission recovery path.

use super::*;
use std::io::Write;
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

struct SubmissionServer {
    endpoint: String,
    requests: Arc<Mutex<Vec<(String, Value)>>>,
    stop: std::sync::mpsc::Sender<()>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl SubmissionServer {
    fn new(mut respond: impl FnMut(usize, &str, &Value, &mut TcpStream) + Send + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = requests.clone();
        let (stop, stopped) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                if stopped.try_recv().is_ok() {
                    break;
                }
                assert!(Instant::now() < deadline, "submission fixture exceeded deadline");
                let (mut stream, _) = match listener.accept() {
                    Ok(connection) => connection,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    Err(error) => panic!("accept failed: {error}"),
                };
                stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                let mut header = Vec::new();
                while !header.ends_with(b"\r\n\r\n") {
                    assert!(header.len() < 8192);
                    let mut byte = [0];
                    stream.read_exact(&mut byte).unwrap();
                    header.push(byte[0]);
                }
                let header = String::from_utf8(header).unwrap();
                let length = header.lines().find_map(|line| {
                    line.to_ascii_lowercase().strip_prefix("content-length: ")
                        .map(|length| length.parse::<usize>().unwrap())
                }).unwrap_or(0);
                assert!(length < 128 * 1024);
                let mut body = vec![0; length];
                stream.read_exact(&mut body).unwrap();
                let body = if body.is_empty() { Value::Null } else { serde_json::from_slice(&body).unwrap() };
                let line = header.lines().next().unwrap().to_owned();
                let index = {
                    let mut requests = captured.lock().unwrap();
                    let index = requests.len();
                    requests.push((line.clone(), body.clone()));
                    index
                };
                respond(index, &line, &body, &mut stream);
            }
        });
        Self { endpoint, requests, stop, worker: Some(worker) }
    }
}

impl Drop for SubmissionServer {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        let result = self.worker.take().unwrap().join();
        if !std::thread::panicking() { result.unwrap(); }
    }
}

fn respond(stream: &mut TcpStream, status: u16, body: &str) {
    write!(stream, "HTTP/1.1 {status} Result\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
}

fn submission_client(endpoint: &str) -> (tempfile::TempDir, NomadClient) {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("config.toml");
    fs::write(&path, format!(r#"route_trivial_local = false
[[backends.nomad]]
[backends.nomad.submission-test]
system = "x86_64-linux"
maximum_concurrent_builds = 1
endpoint = "{endpoint}"
namespace = "telchar"
driver = "raw_exec"
job_name_scope = "submission-test"
poll_interval_seconds = 1
runtime_limit_seconds = 60
transfer_endpoint = "ws://127.0.0.1:7443"
[backends.nomad.submission-test.driver_config]
command = "/bin/true"
[backends.nomad.submission-test.resources]
cpu_mhz = 100
memory_mb = 128
disk_mb = 128
[backends.nomad.submission-test.transfer_authentication]
mode = "workload-identity"
issuer = "{endpoint}"
jwks_url = "{endpoint}/jwks"
audience = "telchar"
[backends.nomad.submission-test.store]
mode = "daemon"
uri = "unix:///nix/var/nix/daemon-socket/socket"
"#)).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let config = crate::service::config::ServiceConfig::load_with_environment(&path, |_| None).unwrap();
    let client = NomadClient::new(config.nomad_backends()[0].clone()).unwrap();
    (root, client)
}

fn submit_recovering(client: &NomadClient, budget: Duration, check: &mut dyn FnMut() -> io::Result<()>) -> io::Result<NomadSubmission> {
    client.submit_rendered_job_with_recovery(
        b"shared-key", 1, &telchar_telemetry::TraceContext::default(),
        render_job(&client.config, b"shared-key").unwrap(), Instant::now() + budget, check,
    )
}

#[test]
fn submission_recovers_leadership_failure_using_frozen_job() {
    let server = SubmissionServer::new(|index, line, _, stream| match index {
        0 => respond(stream, 500, "leadership lost while committing log"),
        1 => {
            assert!(line.starts_with("GET /v1/job/submission-test-"));
            assert!(line.contains("consistent=true"), "{line}");
            respond(stream, 404, "job not found");
        }
        2 => respond(stream, 200, r#"{"EvalID":"evaluation-recovered"}"#),
        _ => panic!("unexpected request: {line}"),
    });
    let (_root, client) = submission_client(&server.endpoint);
    let submission = submit_recovering(&client, Duration::from_secs(3), &mut || Ok(())).unwrap();
    assert_eq!(submission.evaluation_id(), "evaluation-recovered");
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].1, requests[2].1, "callback capability and job body must not change");
    assert_eq!(requests[0].1["Job"]["ID"], submission.job_id());
}

#[test]
fn submission_adopts_committed_job_after_lost_response_without_reposting() {
    let committed = Arc::new(Mutex::new(Value::Null));
    let job = committed.clone();
    let server = SubmissionServer::new(move |index, line, body, stream| match index {
        0 => { *job.lock().unwrap() = body["Job"].clone(); } // Commit, then close without a reply.
        1 => {
            assert!(line.contains("consistent=true"));
            respond(stream, 200, &job.lock().unwrap().to_string());
        }
        _ => panic!("uncertain commit must not be registered twice: {line}"),
    });
    let (_root, client) = submission_client(&server.endpoint);
    let submission = submit_recovering(&client, Duration::from_secs(3), &mut || Ok(())).unwrap();
    assert_eq!(submission.job_id(), committed.lock().unwrap()["ID"]);
    assert!(submission.evaluation_id().is_empty(), "reconciliation cannot invent an evaluation ID");
    assert_eq!(server.requests.lock().unwrap().len(), 2);
}

#[test]
fn submission_reconciliation_unavailability_never_blindly_reposts() {
    let server = SubmissionServer::new(|index, line, _, stream| {
        if index == 0 {
            respond(stream, 503, "unavailable");
        } else {
            assert!(line.starts_with("GET "), "must not write without confirmed absence: {line}");
            respond(stream, 500, "node is not the leader");
        }
    });
    let (_root, client) = submission_client(&server.endpoint);
    let started = Instant::now();
    let error = submit_recovering(&client, Duration::from_millis(450), &mut || Ok(())).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut, "{error:?}");
    assert!(error.to_string().contains("submission recovery exhausted"), "{error}");
    assert!(started.elapsed() < Duration::from_secs(1));
    let requests = server.requests.lock().unwrap();
    assert!((2..=5).contains(&requests.len()), "bounded backoff, not a hot loop: {}", requests.len());
}

#[test]
fn submission_permanent_errors_are_not_retried() {
    for status in [400, 401, 403, 422] {
        let server = SubmissionServer::new(move |index, _, _, stream| {
            assert_eq!(index, 0, "permanent failure retried");
            respond(stream, status, "private validation detail");
        });
        let (_root, client) = submission_client(&server.endpoint);
        let error = submit_recovering(&client, Duration::from_secs(3), &mut || Ok(())).unwrap_err();
        assert!(error.to_string().contains(&status.to_string()), "{error}");
        assert!(!format!("{error:?}").contains("private validation detail"));
        assert_eq!(server.requests.lock().unwrap().len(), 1);
    }
}

#[test]
fn submission_rejects_mismatched_or_stopped_reconciliation_job() {
    for stopped in [false, true] {
        let job = Arc::new(Mutex::new(Value::Null));
        let server = SubmissionServer::new(move |index, _, body, stream| match index {
            0 => {
                let mut stored = body["Job"].clone();
                if stopped { stored["Stop"] = json!(true); }
                else { stored["Meta"]["telchar_submission_sha256"] = json!("mismatch"); }
                *job.lock().unwrap() = stored;
                respond(stream, 500, "node is not the leader");
            }
            1 => respond(stream, 200, &job.lock().unwrap().to_string()),
            _ => panic!("must not overwrite a stopped or mismatched job"),
        });
        let (_root, client) = submission_client(&server.endpoint);
        let error = submit_recovering(&client, Duration::from_secs(3), &mut || Ok(())).unwrap_err();
        assert!(error.to_string().contains("reconciliation identity mismatch"), "{error}");
    }
}

#[test]
fn submission_authority_uncertainty_expires_without_writing() {
    let server = SubmissionServer::new(|_, _, _, _| panic!("uncertain authority must not send HTTP"));
    let (_root, client) = submission_client(&server.endpoint);
    let started = Instant::now();
    let error = submit_recovering(&client, Duration::from_millis(150), &mut || {
        Err(io::Error::new(io::ErrorKind::WouldBlock, "ownership uncertain"))
    }).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(server.requests.lock().unwrap().is_empty());
}

#[test]
fn submission_cancellation_during_backoff_does_not_repost() {
    let server = SubmissionServer::new(|index, _, _, stream| {
        assert_eq!(index, 0);
        respond(stream, 500, "node is not the leader");
    });
    let (_root, client) = submission_client(&server.endpoint);
    let mut checks = 0;
    let error = submit_recovering(&client, Duration::from_secs(3), &mut || {
        checks += 1;
        if checks > 1 { Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled")) } else { Ok(()) }
    }).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    assert_eq!(server.requests.lock().unwrap().len(), 1);
}
