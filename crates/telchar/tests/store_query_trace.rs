//! Captures bounded daemon query telemetry without request data.

use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use telchar::fixture::nix::{NixFixture, TrustMode};
use telchar::store::GatewayStoreEndpoint;
use telchar::store::query::{GatewayStoreQuery, QueryValidPathsStore};

#[derive(Clone)]
struct Capture(Arc<Mutex<Vec<u8>>>);
impl Write for Capture {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
fn capture(level: tracing::Level, operation: impl FnOnce()) -> String {
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let writer = Capture(bytes.clone());
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(level)
        .without_time()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    tracing::subscriber::with_default(subscriber, operation);
    String::from_utf8(bytes.lock().unwrap().clone()).unwrap()
}

#[test]
fn real_query_trace_reports_daemon_phases_without_paths() {
    let fixture = NixFixture::create().unwrap();
    let mut daemon = fixture.start_daemon(TrustMode::Trusted).unwrap();
    let endpoint = GatewayStoreEndpoint::parse(&daemon.store_url()).unwrap();
    let trace = capture(tracing::Level::TRACE, || {
        let mut connection = telchar::store::GatewayStoreConnection::connect(&endpoint).unwrap();
        assert!(connection.query_valid_paths(&[], false).unwrap().is_empty());
    });
    for phase in [
        "store.daemon.connected",
        "store.daemon.handshake",
        "store.daemon.query_valid_paths",
    ] {
        assert!(trace.contains(phase), "missing {phase}: {trace}");
    }
    assert!(trace.contains("elapsed_us="), "{trace}");
    assert!(!trace.contains("sensitive-"), "{trace}");
    assert!(!trace.contains(&daemon.store_url()), "{trace}");
    assert!(!trace.contains("NIX_CONFIG"), "{trace}");
    let filtered = capture(tracing::Level::INFO, || {
        let mut connection = telchar::store::GatewayStoreConnection::connect(&endpoint).unwrap();
        connection.query_valid_paths(&[], false).unwrap();
    });
    assert!(filtered.is_empty(), "{filtered}");
    daemon.stop().unwrap();
    fixture.cleanup().unwrap();
}

#[test]
fn repeated_absent_outputs_are_queried_as_a_set() {
    let socket = std::env::var("NIX_DAEMON_SOCKET_PATH").unwrap();
    let endpoint = GatewayStoreEndpoint::parse(&format!("unix://{socket}")).unwrap();
    let mut query = GatewayStoreQuery::new(endpoint);
    let path = b"/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-absent-output".to_vec();
    assert!(
        query
            .query_valid_paths(&[path.clone(), path], false)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn connection_failure_trace_is_bounded() {
    let mut query = GatewayStoreQuery::new(
        GatewayStoreEndpoint::parse("unix:///nonexistent/sensitive-socket-marker").unwrap(),
    );
    let trace = capture(tracing::Level::WARN, || {
        let error = query
            .query_valid_paths(
                &[b"/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-sensitive-path-marker".to_vec()],
                false,
            )
            .unwrap_err();
        assert!(!error.to_string().contains("sensitive-"));
    });
    assert!(trace.contains("store.daemon.operation_failed"), "{trace}");
    assert!(trace.contains("operation=\"connect\""), "{trace}");
    assert!(trace.contains("error_kind=NotFound"), "{trace}");
    assert!(!trace.contains("sensitive-"), "{trace}");
}

#[test]
fn stalled_handshake_reports_operation_without_peer_payload() {
    use std::os::unix::net::UnixListener;
    use std::time::Duration;
    let directory =
        std::env::temp_dir().join(format!("telchar-query-trace-{}", std::process::id()));
    std::fs::create_dir(&directory).unwrap();
    let socket = directory.join("sensitive-socket-marker");
    let listener = UnixListener::bind(&socket).unwrap();
    let peer = std::thread::spawn(move || {
        let (_stream, _) = listener.accept().unwrap();
        std::thread::sleep(Duration::from_millis(150));
    });
    let endpoint = GatewayStoreEndpoint::parse(&format!("unix://{}", socket.display())).unwrap();
    let trace = capture(tracing::Level::WARN, || {
        let error = telchar::store::GatewayStoreConnection::connect_with_timeout(
            &endpoint,
            Duration::from_millis(20),
        )
        .err()
        .unwrap();
        assert!(!error.to_string().contains("sensitive-"));
    });
    peer.join().unwrap();
    std::fs::remove_dir_all(directory).unwrap();
    assert!(trace.contains("operation=\"handshake\""), "{trace}");
    assert!(trace.contains("error_kind="), "{trace}");
    assert!(!trace.contains("sensitive-"), "{trace}");
}

#[test]
fn relay_failure_reports_io_phase_without_error_payload() {
    struct FailedReader {
        fail: bool,
        input: &'static [u8],
    }
    impl io::Read for FailedReader {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            if self.fail {
                Err(io::Error::new(
                    io::ErrorKind::ConnectionReset,
                    "sensitive-error-marker",
                ))
            } else {
                self.input.read(buffer)
            }
        }
    }
    struct FailedWriter {
        phase: &'static str,
    }
    impl Write for FailedWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.phase == "write" {
                Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "sensitive-error-marker",
                ))
            } else {
                Ok(bytes.len())
            }
        }
        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "sensitive-error-marker",
            ))
        }
    }
    for phase in ["read", "write", "flush"] {
        let expected_kind = if phase == "read" {
            io::ErrorKind::ConnectionReset
        } else {
            io::ErrorKind::BrokenPipe
        };
        let trace = capture(tracing::Level::WARN, || {
            let error = telchar::service::ipc::copy_bounded(
                FailedReader {
                    fail: phase == "read",
                    input: b"sensitive-wire-marker",
                },
                FailedWriter { phase },
            )
            .unwrap_err();
            assert_eq!(error.kind(), expected_kind);
        });
        assert!(trace.contains("ipc.relay.failed"), "{trace}");
        assert!(trace.contains(&format!("phase=\"{phase}\"")), "{trace}");
        assert!(trace.contains(&format!("{expected_kind:?}")), "{trace}");
        assert!(!trace.contains("sensitive-"), "{trace}");
    }
}

#[test]
fn real_relay_trace_marks_boundaries_not_payload_or_each_buffer() {
    let input = vec![42; telchar::service::ipc::MAX_FRONTEND_BUFFER_BYTES * 3];
    let mut output = Vec::new();
    let trace = capture(tracing::Level::TRACE, || {
        telchar::service::ipc::copy_bounded(input.as_slice(), &mut output).unwrap();
    });
    assert_eq!(output, input);
    assert_eq!(trace.matches("ipc.relay.first_bytes").count(), 1, "{trace}");
    assert_eq!(trace.matches("ipc.relay.finished").count(), 1, "{trace}");
    let filtered = capture(tracing::Level::INFO, || {
        telchar::service::ipc::copy_bounded(input.as_slice(), std::io::sink()).unwrap();
    });
    assert!(filtered.contains("ipc.relay.completed"), "{filtered}");
    assert!(filtered.contains("reason=\"source-eof\""), "{filtered}");
    assert!(
        filtered.contains(&format!("forwarded_bytes={}", input.len())),
        "{filtered}"
    );
}
