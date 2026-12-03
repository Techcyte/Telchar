//! Checks scoped export stream ownership against an isolated real daemon.

use super::StoreExportBackend;
use crate::fixture::nix::{NixFixture, TrustMode};
use std::net::Shutdown;
use std::path::Path;

#[test]
fn parallel_derivation_readers_reuse_and_discard_their_own_streams() {
    let socket = std::env::var("NIX_DAEMON_SOCKET_PATH").expect("isolated canonical daemon socket");
    let endpoint = super::GatewayStoreEndpoint::parse(&format!("unix://{socket}")).unwrap();
    let output = std::process::Command::new("nix-instantiate").args(["--expr", r#"derivation { name = "reader-stream"; system = builtins.currentSystem; builder = "/bin/sh"; }"#]).output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let path = std::path::PathBuf::from(String::from_utf8(output.stdout).unwrap().trim());
    let paths = vec![path; 3];
    let mut backend = super::GatewayStoreExportBackend::new(endpoint);
    let first = backend.read_derivations(&paths).unwrap();
    assert!(first.iter().all(Result::is_ok));
    assert_eq!(backend.readers.len(), 3);
    let handle = backend.readers[1]
        .connection
        .as_ref()
        .unwrap()
        .shutdown_handle()
        .unwrap();
    handle.shutdown(Shutdown::Both).unwrap();
    let second = backend.read_derivations(&paths).unwrap();
    assert!(second[0].is_ok());
    assert!(second[1].is_err());
    assert!(second[2].is_ok());
    assert!(backend.readers[1].connection.is_none());
    assert!(backend.readers[0].connection.is_some());
    assert!(backend.readers[2].connection.is_some());
    let recovered = backend.read_derivations(&paths).unwrap();
    assert!(recovered.iter().all(Result::is_ok));
    for (expected, actual) in first.into_iter().zip(recovered) {
        assert_eq!(expected.unwrap(), actual.unwrap());
    }
}

#[test]
fn derivation_readers_start_transport_requests_concurrently() {
    use std::io::{Read, Write};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    let daemon = std::env::var("NIX_DAEMON_SOCKET_PATH").unwrap();
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("readers.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint =
        super::GatewayStoreEndpoint::parse(&format!("unix://{}", socket.display())).unwrap();
    let (started_tx, started_rx) = mpsc::channel();
    let mut releases = Vec::new();
    let mut gates = Vec::new();
    for _ in 0..3 {
        let (tx, rx) = mpsc::channel();
        releases.push(tx);
        gates.push(rx);
    }
    let proxy = std::thread::spawn(move || {
        std::thread::scope(|scope| {
            let deadline = Instant::now() + Duration::from_secs(10);
            for gate in gates {
                let stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            if Instant::now() >= deadline {
                                return;
                            }
                            std::thread::sleep(Duration::from_millis(1));
                        }
                        Err(error) => panic!("proxy accept: {error}"),
                    }
                };
                let daemon = daemon.clone();
                let started = started_tx.clone();
                scope.spawn(move || {
                    let mut client = stream;
                    client
                        .set_read_timeout(Some(Duration::from_secs(10)))
                        .unwrap();
                    let mut first = [0];
                    client.read_exact(&mut first).unwrap();
                    started.send(()).unwrap();
                    gate.recv().unwrap();
                    let mut upstream = UnixStream::connect(daemon).unwrap();
                    upstream.write_all(&first).unwrap();
                    let mut client_read = client.try_clone().unwrap();
                    let mut upstream_write = upstream.try_clone().unwrap();
                    std::thread::scope(|scope| {
                        scope.spawn(move || {
                            let result = std::io::copy(&mut client_read, &mut upstream_write);
                            upstream_write.shutdown(Shutdown::Write).unwrap();
                            result.unwrap();
                        });
                        std::io::copy(&mut upstream, &mut client).unwrap();
                    });
                });
            }
        });
    });
    let paths =
        vec![std::path::PathBuf::from("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-absent.drv"); 3];
    let load = std::thread::spawn(move || {
        let mut backend = super::GatewayStoreExportBackend::new(endpoint);
        backend.read_derivations(&paths).unwrap()
    });
    let mut started = 0;
    for _ in 0..3 {
        if started_rx.recv_timeout(Duration::from_secs(10)).is_err() {
            break;
        }
        started += 1;
    }
    for release in releases {
        let _ = release.send(());
    }
    let results = load.join().unwrap();
    proxy.join().unwrap();
    assert_eq!(started, 3, "all requests start before any daemon response");
    assert_eq!(results.len(), 3);
    assert!(results.iter().all(Result::is_err));
}

#[test]
fn absent_path_preserves_consumed_daemon_connection() {
    let socket = std::env::var("NIX_DAEMON_SOCKET_PATH").expect("isolated canonical daemon socket");
    let endpoint = super::GatewayStoreEndpoint::parse(&format!("unix://{socket}")).unwrap();
    let mut backend = super::GatewayStoreExportBackend::new(endpoint);
    backend
        .with_connection(|connection| connection.query_missing(&[]))
        .unwrap();
    let handle = backend
        .connection
        .as_ref()
        .unwrap()
        .shutdown_handle()
        .unwrap();
    let error = backend
        .query_path_info(Path::new(
            "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-absent",
        ))
        .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    assert!(
        backend.connection.is_some(),
        "consumed absent response retains stream"
    );
    handle.shutdown(Shutdown::Both).unwrap();
    backend
        .with_connection(|connection| connection.query_missing(&[]))
        .expect_err("next operation uses the retained socket rather than reconnecting");
    assert!(
        backend.connection.is_none(),
        "broken transport discards stream"
    );
    backend
        .with_connection(|connection| connection.query_missing(&[]))
        .expect("operation after transport failure reconnects");
    drop(backend);
}

#[test]
fn failed_export_operation_discards_stream_without_replay() {
    for _ in 0..20 {
        let fixture = NixFixture::create().expect("fixture creates");
        let mut daemon = fixture
            .start_daemon(TrustMode::Trusted)
            .expect("real daemon starts");
        let mut backend = daemon.export_backend().expect("exporter creates");
        backend
            .with_connection(|connection| connection.query_missing(&[]))
            .expect("real query completes");
        let handle = backend
            .connection
            .as_ref()
            .unwrap()
            .shutdown_handle()
            .unwrap();
        let mut attempts = 0;
        let error = backend
            .with_connection(|connection| {
                attempts += 1;
                handle.shutdown(Shutdown::Both)?;
                connection.query_missing(&[])
            })
            .expect_err("closed socket fails");
        assert_eq!(error.to_string(), "gateway Nix daemon connection failed");
        assert_eq!(attempts, 1, "failed operation is not replayed");
        assert!(backend.connection.is_none(), "failed stream is discarded");
        backend
            .with_connection(|connection| connection.query_missing(&[]))
            .expect("next operation reconnects");
        assert!(backend.connection.is_some());
        backend
            .query_path_info(Path::new(
                "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-absent",
            ))
            .expect_err("unregistered path fails metadata query");
        assert!(
            backend.connection.is_none(),
            "rejected noncanonical store path discards stream"
        );
        backend
            .with_connection(|connection| connection.query_missing(&[]))
            .expect("query after rejected store path reconnects");
        drop(handle);
        drop(backend);
        daemon.stop().expect("daemon stops");
        fixture.cleanup().expect("fixture cleans");
    }
}

#[test]
#[ignore = "requires TELCHAR_EXPORT_TEST_STORE and TELCHAR_EXPORT_TEST_PATH for a real canonical store"]
fn verified_export_failure_discards_connection() {
    use super::{GatewayStoreEndpoint, GatewayStoreExportBackend, export_verified_nar};
    use std::io::Read;

    let endpoint =
        GatewayStoreEndpoint::parse(&std::env::var("TELCHAR_EXPORT_TEST_STORE").unwrap()).unwrap();
    let path = std::path::PathBuf::from(std::env::var("TELCHAR_EXPORT_TEST_PATH").unwrap());
    let mut backend = GatewayStoreExportBackend::new(endpoint);
    let mut bytes = Vec::new();
    let first = export_verified_nar(&path, &mut bytes, &mut backend).unwrap();
    let mut handle = backend
        .connection
        .as_ref()
        .unwrap()
        .shutdown_handle()
        .unwrap();
    let second = export_verified_nar(&path, &mut std::io::sink(), &mut backend).unwrap();
    assert_eq!(first, second);
    assert_eq!(first.nar_size, bytes.len() as u64);
    let mut full = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .unwrap();
    let error = export_verified_nar(&path, &mut full, &mut backend)
        .expect_err("real destination write failure propagates");
    assert_eq!(error.raw_os_error(), Some(libc::ENOSPC));
    assert!(backend.connection.is_none());
    assert_eq!(
        handle.read(&mut [0]).unwrap(),
        0,
        "discard shuts cloned handles"
    );
    let recovered = export_verified_nar(&path, &mut std::io::sink(), &mut backend).unwrap();
    assert_eq!(first, recovered);
    assert!(backend.connection.is_some());
    let contents = super::load_stored_derivation(&path, 1024, &mut backend).unwrap();
    assert!(!contents.is_empty());
    let error = super::load_stored_derivation(&path, 0, &mut backend)
        .expect_err("bounded derivation read fails");
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    assert!(backend.connection.is_none());
    assert_eq!(
        super::load_stored_derivation(&path, 1024, &mut backend).unwrap(),
        contents
    );

    let mut permissions = std::fs::metadata(&path).unwrap().permissions();
    use std::os::unix::fs::PermissionsExt;
    permissions.set_mode(0o644);
    std::fs::set_permissions(&path, permissions).unwrap();
    let mut corrupted = contents.clone();
    corrupted[0] ^= 1;
    std::fs::write(&path, &corrupted).unwrap();
    let error = export_verified_nar(&path, &mut std::io::sink(), &mut backend)
        .expect_err("real daemon bytes must match registered hash");
    assert_eq!(error.to_string(), "exported NAR hash mismatch");
    assert!(
        backend.connection.is_none(),
        "post-transfer verification failure discards stream"
    );
    let error = super::load_stored_derivation(&path, 1024, &mut backend)
        .expect_err("derivation hash verification fails");
    assert_eq!(error.to_string(), "exported derivation NAR hash mismatch");
    assert!(backend.connection.is_none());
    std::fs::write(&path, &contents).unwrap();
    assert_eq!(
        export_verified_nar(&path, &mut std::io::sink(), &mut backend).unwrap(),
        first
    );
    backend.discard_connection();
    assert!(backend.connection.is_none());
}
