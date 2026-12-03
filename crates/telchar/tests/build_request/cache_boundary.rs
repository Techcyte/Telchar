//! Measures actual daemon narinfo probes, not the batch callback's own response.
use super::*;
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use telchar::service::config::OutputSubstitution;
use telchar::store::substitution::{GatewayStoreSubstitution, StoreSubstitutionBackend};

#[derive(Default)]
struct Counts {
    narinfos: AtomicUsize,
    active: AtomicUsize,
    peak: AtomicUsize,
    first: AtomicUsize,
    second: AtomicUsize,
}

fn response(mut stream: TcpStream, counts: &Counts, rendezvous: &(Mutex<()>, Condvar)) {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut request = Vec::new();
    let mut byte = [0];
    while !request.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte).unwrap();
        request.push(byte[0]);
    }
    let narinfo = String::from_utf8_lossy(&request)
        .lines()
        .next()
        .unwrap()
        .contains(".narinfo");
    let (status, body) = if narinfo {
        counts.narinfos.fetch_add(1, Ordering::SeqCst);
        if String::from_utf8_lossy(&request)
            .lines()
            .next()
            .unwrap()
            .contains("/first/")
        {
            counts.first.fetch_add(1, Ordering::SeqCst);
        } else {
            counts.second.fetch_add(1, Ordering::SeqCst);
        }
        let active = counts.active.fetch_add(1, Ordering::SeqCst) + 1;
        counts.peak.fetch_max(active, Ordering::SeqCst);
        // Simulated 10ms latency is paid by every actual narinfo HTTP request,
        // independently of batching. Timing is diagnostic, never a pass threshold.
        let guard = rendezvous.0.lock().unwrap();
        let _ = rendezvous
            .1
            .wait_timeout(guard, Duration::from_millis(10))
            .unwrap();
        counts.active.fetch_sub(1, Ordering::SeqCst);
        ("404 Not Found", "")
    } else {
        (
            "200 OK",
            "StoreDir: /nix/store\nWantMassQuery: 1\nPriority: 40\n",
        )
    };
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
}

fn balanced_graph(count: usize) -> super::graph::Store {
    let mut fixture = super::graph::graph(count, false);
    // Hex digits used here are a subset of Nix base32 except e.
    let paths = (0..count)
        .map(|index| {
            format!(
                "/nix/store/{}-cache-node-{index}.drv",
                format!("{index:032x}").replace('e', "v")
            )
        })
        .collect::<Vec<_>>();
    fixture.0.clear();
    for index in 0..count {
        let children = [index * 2 + 1, index * 2 + 2]
            .into_iter()
            .filter(|child| *child < count)
            .collect::<Vec<_>>();
        let inputs = children
            .iter()
            .map(|child| format!("(\"{}\",[\"out\"])", paths[*child]))
            .collect::<Vec<_>>()
            .join(",");
        let output = paths[index].trim_end_matches(".drv");
        let contents = format!(
            "Derive([(\"out\",\"{output}\",\"\",\"\")],[{inputs}],[],\"x86_64-linux\",\"/bin/sh\",[],[(\"out\",\"{output}\")])"
        );
        fixture.0.insert(
            PathBuf::from(&paths[index]),
            regular_nar(contents.as_bytes()),
        );
    }
    fixture
}

#[test]
fn balanced_cold_graph_overlaps_real_daemon_cache_probes() {
    cache_probes(false);
}

#[test]
fn mostly_valid_balanced_graph_checks_only_missing_selected_outputs() {
    cache_probes(true);
}

fn cache_probes(mostly_valid: bool) {
    if std::env::var_os("TELCHAR_STORE_ROOT").is_none() {
        let result = Command::new("bash")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../tests/canonical-store.sh"
            ))
            .arg(std::env::current_exe().unwrap())
            .args([
                "--exact",
                if mostly_valid { "cache_boundary::mostly_valid_balanced_graph_checks_only_missing_selected_outputs" }
                else { "cache_boundary::balanced_cold_graph_overlaps_real_daemon_cache_probes" },
                "--nocapture",
            ])
            .status()
            .unwrap();
        assert!(result.success());
        return;
    }
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let counts = Arc::new(Counts::default());
    let stopped = Arc::new(AtomicBool::new(false));
    let server_counts = counts.clone();
    let server_stopped = stopped.clone();
    let server = std::thread::spawn(move || {
        let rendezvous = Arc::new((Mutex::new(()), Condvar::new()));
        std::thread::scope(|scope| {
            while !server_stopped.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let counts = server_counts.clone();
                        let rendezvous = rendezvous.clone();
                        scope.spawn(move || response(stream, &counts, &rendezvous));
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        std::thread::yield_now()
                    }
                    Err(error) => panic!("{error}"),
                }
            }
        });
    });
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("cache-daemon.sock");
    let config = format!(
        "{}\nsubstituters = http://{address}/first http://{address}/second\nrequire-sigs = false\nhttp-connections = 8\n",
        std::env::var("NIX_CONFIG").unwrap()
    );
    let mut daemon = Command::new("nix-daemon")
        .env("NIX_DAEMON_SOCKET_PATH", &socket)
        .env("NIX_CONFIG", config)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stderr = daemon.stderr.take().unwrap();
    let diagnostics = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        stderr.read_to_end(&mut bytes).unwrap();
        bytes
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !socket.exists() {
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
    let mut fixture = balanced_graph(5_000);
    let root = fixture.0.keys().next().unwrap().clone();
    if mostly_valid {
        let valid = fixture.0.keys().skip(501).cloned().collect::<Vec<_>>();
        for path in valid {
            fixture
                .0
                .insert(path.with_extension(""), regular_nar(b"registered output"));
        }
    }
    struct Roots;
    impl telchar::store::export::TemporaryRoots for Roots {
        fn retain(&mut self, _: &[u8]) -> io::Result<()> {
            Ok(())
        }
    }
    let endpoint =
        telchar::store::GatewayStoreEndpoint::parse(&format!("unix://{}", socket.display()))
            .unwrap();
    let mut substitution = GatewayStoreSubstitution::new(endpoint);
    let mut batches = BTreeMap::new();
    let started = std::time::Instant::now();
    let result = BuildRequest::load_stored_builds_with_output_realization(
        &[root],
        &mut fixture,
        &mut Roots,
        &backends("x86_64-linux", &[]),
        Default::default(),
        &mut |_| Ok(false),
        false,
        OutputSubstitution::ForceOn,
        &mut |paths| {
            *batches.entry(paths.len()).or_insert(0) += 1;
            let result = substitution.realize_outputs(paths)?;
            assert!(result.failure.is_none());
            Ok(result.valid)
        },
    );
    daemon.kill().unwrap();
    daemon.wait().unwrap();
    let diagnostics = diagnostics.join().unwrap();
    stopped.store(true, Ordering::SeqCst);
    server.join().unwrap();
    eprintln!(
        "actual_nix_http_miss nodes=5000 mostly_valid={mostly_valid} narinfo={} peak_http={} batches={batches:?} elapsed_ms={} simulated_boundary_wait_ms=10",
        counts.narinfos.load(Ordering::SeqCst),
        counts.peak.load(Ordering::SeqCst),
        started.elapsed().as_millis()
    );
    assert!(
        result.is_ok(),
        "loader={result:?} daemon={}",
        String::from_utf8_lossy(&diagnostics)
    );
    assert_eq!(
        result.unwrap().0.len(),
        if mostly_valid { 501 } else { 5_000 }
    );
    let missing = if mostly_valid { 500 } else { 4_999 };
    assert_eq!(counts.first.load(Ordering::SeqCst), missing);
    assert_eq!(counts.second.load(Ordering::SeqCst), missing);
    assert_eq!(counts.narinfos.load(Ordering::SeqCst), missing * 2);
    assert!(
        counts.peak.load(Ordering::SeqCst) >= 4,
        "balanced graph must overlap real cache requests, not only sibling pairs"
    );
    assert!(counts.peak.load(Ordering::SeqCst) <= 8);
}
