//! Tests gateway-store substitution through the typed EnsurePath worker operation.

use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::thread;

use nix_worker_protocol::{CLIENT_WORKER_MAGIC, SERVER_WORKER_MAGIC, STDERR_LAST};
use telchar::store::substitution::{GatewayStoreSubstitution, StoreSubstitutionBackend};

#[test]
fn ensure_path_uses_configured_gateway_daemon() {
    let root =
        std::env::temp_dir().join(format!("telchar-store-substitution-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir(&root).expect("fixture root creates");
    let socket = root.join("daemon.sock");
    let listener = UnixListener::bind(&socket).expect("fixture daemon binds");
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("fixture daemon accepts");
        assert_eq!(read_integer(&mut stream), CLIENT_WORKER_MAGIC);
        let client_version = read_integer(&mut stream);
        write_integer(&mut stream, SERVER_WORKER_MAGIC);
        write_integer(&mut stream, client_version);
        stream.flush().expect("server version flushes");
        assert_eq!(read_integer(&mut stream), 0);
        write_integer(&mut stream, 0);
        stream.flush().expect("feature negotiation flushes");
        assert_eq!(read_integer(&mut stream), 0);
        assert_eq!(read_integer(&mut stream), 0);
        write_string(&mut stream, b"2.34.8");
        write_integer(&mut stream, 1);
        write_integer(&mut stream, STDERR_LAST);
        stream.flush().expect("post-handshake flushes");
        assert_eq!(read_integer(&mut stream), 10);
        assert_eq!(
            read_string(&mut stream),
            b"/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-cached"
        );
        write_integer(&mut stream, STDERR_LAST);
        write_integer(&mut stream, 1);
        stream.flush().expect("operation flushes");
    });
    let endpoint =
        telchar::store::GatewayStoreEndpoint::parse(&format!("unix://{}", socket.display()))
            .expect("endpoint parses");
    let mut substitution = GatewayStoreSubstitution::new(endpoint);

    substitution
        .ensure_path(b"/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-cached")
        .expect("path substitutes");

    server.join().expect("fixture daemon joins");
    std::fs::remove_dir_all(root).expect("fixture removes");
}

fn read_integer(input: &mut impl Read) -> u64 {
    let mut value = [0_u8; 8];
    input.read_exact(&mut value).expect("integer reads");
    u64::from_le_bytes(value)
}

fn write_integer(output: &mut impl Write, value: u64) {
    output
        .write_all(&value.to_le_bytes())
        .expect("integer writes");
}

fn read_string(input: &mut impl Read) -> Vec<u8> {
    let length = read_integer(input) as usize;
    let mut value = vec![0_u8; length];
    input.read_exact(&mut value).expect("string reads");
    let mut padding = vec![0_u8; (8 - length % 8) % 8];
    input.read_exact(&mut padding).expect("padding reads");
    value
}

fn write_string(output: &mut impl Write, value: &[u8]) {
    write_integer(output, value.len() as u64);
    output.write_all(value).expect("string writes");
    output
        .write_all(&vec![0_u8; (8 - value.len() % 8) % 8])
        .expect("padding writes");
}

fn handshake(stream: &mut (impl Read + Write)) {
    assert_eq!(read_integer(stream), CLIENT_WORKER_MAGIC);
    let version = read_integer(stream);
    write_integer(stream, SERVER_WORKER_MAGIC);
    write_integer(stream, version);
    stream.flush().unwrap();
    assert_eq!(read_integer(stream), 0);
    write_integer(stream, 0);
    stream.flush().unwrap();
    assert_eq!(read_integer(stream), 0);
    assert_eq!(read_integer(stream), 0);
    write_string(stream, b"2.34.8");
    write_integer(stream, 1);
    write_integer(stream, STDERR_LAST);
    stream.flush().unwrap();
}

fn read_paths(stream: &mut impl Read) -> Vec<Vec<u8>> {
    (0..read_integer(stream)).map(|_| read_string(stream)).collect()
}

#[test]
fn cold_output_batch_uses_one_handshake_and_consumes_missing_response() {
    let root = tempfile::tempdir().unwrap();
    let socket = root.path().join("daemon.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let paths = (0..1024).map(|index| format!("/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-cold-{index}").into_bytes()).collect::<Vec<_>>();
    let expected = paths.clone();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        handshake(&mut stream);
        assert_eq!(read_integer(&mut stream), 40, "QueryMissing, not per-path EnsurePath");
        assert_eq!(read_paths(&mut stream), expected);
        write_integer(&mut stream, STDERR_LAST);
        write_integer(&mut stream, 0); // will_build
        write_integer(&mut stream, 0); // will_substitute
        write_integer(&mut stream, expected.len() as u64);
        for path in &expected { write_string(&mut stream, path); }
        write_integer(&mut stream, 0); // download size
        write_integer(&mut stream, 0); // NAR size
        stream.flush().unwrap();
        assert_eq!(read_integer(&mut stream), 31, "same connection checks registration");
        assert_eq!(read_paths(&mut stream), expected);
        assert_eq!(read_integer(&mut stream), 0, "no implicit substitution");
        write_integer(&mut stream, STDERR_LAST);
        write_integer(&mut stream, 0);
        stream.flush().unwrap();
    });
    let endpoint = telchar::store::GatewayStoreEndpoint::parse(&format!("unix://{}", socket.display())).unwrap();
    assert!(GatewayStoreSubstitution::new(endpoint).realize_outputs(&paths).unwrap().is_empty());
    server.join().unwrap();
}

#[test]
fn broken_batch_connection_is_not_reused_or_reported_as_a_miss() {
    let root = tempfile::tempdir().unwrap();
    let socket = root.path().join("daemon.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let server = thread::spawn(move || {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            handshake(&mut stream);
            assert_eq!(read_integer(&mut stream), 40);
            assert_eq!(read_paths(&mut stream).len(), 1);
            // Truncated query response must invalidate this connection.
            write_integer(&mut stream, STDERR_LAST);
            write_integer(&mut stream, 0);
            stream.flush().unwrap();
        }
    });
    let endpoint = telchar::store::GatewayStoreEndpoint::parse(&format!("unix://{}", socket.display())).unwrap();
    let mut store = GatewayStoreSubstitution::new(endpoint);
    for _ in 0..2 {
        assert!(store.realize_outputs(&[b"/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-missing".to_vec()]).is_err());
    }
    server.join().unwrap();
}

#[test]
fn real_daemon_output_batches_consume_missing_and_present_responses() {
    let socket = std::env::var("NIX_DAEMON_SOCKET_PATH").expect("run inside tests/canonical-store.sh");
    let endpoint = telchar::store::GatewayStoreEndpoint::parse(&format!("unix://{socket}")).unwrap();
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("batch-present");
    std::fs::write(&source, b"batch present").unwrap();
    let result = std::process::Command::new("nix-store").arg("--add").arg(&source).output().unwrap();
    assert!(result.status.success(), "{result:?}");
    let present = String::from_utf8(result.stdout).unwrap().trim().as_bytes().to_vec();
    let absent = b"/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-absent-batch".to_vec();
    let mut store = GatewayStoreSubstitution::new(endpoint);
    for _ in 0..2 {
        assert_eq!(store.realize_outputs(&[present.clone(), absent.clone()]).unwrap(), [present.clone()].into());
        assert!(store.realize_outputs(std::slice::from_ref(&absent)).unwrap().is_empty());
    }
}

#[test]
fn cache_plan_only_realizes_selected_outputs_not_transitive_references() {
    let root = tempfile::tempdir().unwrap();
    let socket = root.path().join("daemon.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let selected = b"/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-selected".to_vec();
    let reference = b"/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-reference".to_vec();
    let expected = selected.clone();
    let server = thread::spawn(move || {
        let (mut query, _) = listener.accept().unwrap();
        handshake(&mut query);
        assert_eq!(read_integer(&mut query), 40);
        assert_eq!(read_paths(&mut query), vec![expected.clone()]);
        write_integer(&mut query, STDERR_LAST);
        write_integer(&mut query, 0);
        write_integer(&mut query, 2);
        write_string(&mut query, &expected);
        write_string(&mut query, &reference);
        write_integer(&mut query, 0);
        write_integer(&mut query, 10);
        write_integer(&mut query, 10);
        query.flush().unwrap();
        let (mut build, _) = listener.accept().unwrap();
        handshake(&mut build);
        assert_eq!(read_integer(&mut build), 46);
        assert_eq!(read_paths(&mut build), vec![expected.clone()]);
        assert_eq!(read_integer(&mut build), 0);
        nix_worker_protocol::write_build_paths_with_results_success_response(
            &mut build, nix_worker_protocol::LATEST_WORKER_VERSION, [(expected.as_slice(), false)],
        ).unwrap();
        assert_eq!(read_integer(&mut query), 31);
        assert_eq!(read_paths(&mut query), vec![expected.clone()]);
        assert_eq!(read_integer(&mut query), 0);
        write_integer(&mut query, STDERR_LAST);
        write_integer(&mut query, 1);
        write_string(&mut query, &expected);
        query.flush().unwrap();
    });
    let endpoint = telchar::store::GatewayStoreEndpoint::parse(&format!("unix://{}", socket.display())).unwrap();
    assert_eq!(GatewayStoreSubstitution::new(endpoint).realize_outputs(std::slice::from_ref(&selected)).unwrap(), [selected].into());
    server.join().unwrap();
}
