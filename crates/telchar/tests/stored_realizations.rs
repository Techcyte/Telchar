//! Compares bounded stored-graph output identities with the pinned daemon.

use nix_worker_protocol::{WorkerClient, WorkerOptions};
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::process::Command;
use telchar::backend::{BackendKind, BackendTarget};
use telchar::build::{BuildRequest, StoredBuildLimits};

fn word(input: &mut impl Read) -> u64 {
    let mut bytes = [0; 8];
    input.read_exact(&mut bytes).unwrap();
    u64::from_le_bytes(bytes)
}
fn string(input: &mut impl Read) -> Vec<u8> {
    let len = word(input) as usize;
    let mut bytes = vec![0; len];
    input.read_exact(&mut bytes).unwrap();
    input.read_exact(&mut vec![0; (8 - len % 8) % 8]).unwrap();
    bytes
}

fn fields(input: &mut impl Read) {
    for _ in 0..word(input) {
        match word(input) {
            0 => {
                word(input);
            }
            1 => {
                string(input);
            }
            kind => panic!("field {kind}"),
        }
    }
}

#[test]
#[ignore = "local real-store loading benchmark; run inside disposable canonical store"]
fn measures_real_store_graph_loading() {
    use telchar::store::export::{GatewayStoreExportBackend, StoreExportBackend};
    let socket = std::env::var("NIX_DAEMON_SOCKET_PATH").unwrap();
    let expression = r#"let
        leaf = derivation { name = "load-shared"; system = builtins.currentSystem; builder = "/bin/sh"; };
        nodes = builtins.genList (i: derivation { name = "load-node-${toString i}"; system = builtins.currentSystem; builder = "/bin/sh"; inherit leaf; }) 1000;
        in derivation { name = "load-root"; system = builtins.currentSystem; builder = "/bin/sh"; inherit nodes; }"#;
    let output = Command::new("nix-instantiate")
        .args(["--expr", expression])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let root = std::path::PathBuf::from(String::from_utf8(output.stdout).unwrap().trim());
    let system = Command::new("nix-instantiate")
        .args(["--eval", "--expr", "builtins.currentSystem"])
        .output()
        .unwrap();
    assert!(system.status.success());
    let system = String::from_utf8(system.stdout).unwrap();
    let targets = [BackendTarget::new(
        "local",
        BackendKind::Local,
        system.trim().trim_matches('"'),
        [] as [&str; 0],
    )
    .unwrap()];
    let mut expected = None;
    for workers in [1, 8] {
        let mut export = GatewayStoreExportBackend::new(
            telchar::store::daemon::GatewayStoreEndpoint::parse(&format!("unix://{socket}"))
                .unwrap(),
        );
        let mut roots = export.temporary_roots().unwrap();
        let started = std::time::Instant::now();
        let (builds, realizations) = BuildRequest::load_stored_builds_with_realizations(
            std::slice::from_ref(&root),
            &mut export,
            roots.as_mut(),
            &targets,
            StoredBuildLimits::default()
                .with_read_workers(workers)
                .unwrap(),
            &mut |_| Ok(false),
        )
        .unwrap();
        eprintln!(
            "real-store nodes={} edges=2001 workers={workers} load_ms={}",
            builds.len(),
            started.elapsed().as_millis()
        );
        assert_eq!(builds.len(), 1002);
        let realizations = realizations
            .into_iter()
            .map(|(path, outputs)| {
                (
                    path,
                    outputs
                        .into_iter()
                        .map(|output| (output.id().to_owned(), output.path().to_owned()))
                        .collect::<Vec<_>>(),
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        if let Some((expected_builds, expected_realizations)) = &expected {
            assert_eq!(&builds, expected_builds);
            assert_eq!(&realizations, expected_realizations);
        } else {
            expected = Some((builds, realizations));
        }
    }
    let barrier = std::sync::Barrier::new(3);
    let started = std::time::Instant::now();
    std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for _ in 0..2 {
            handles.push(scope.spawn(|| {
                let mut export = GatewayStoreExportBackend::new(
                    telchar::store::daemon::GatewayStoreEndpoint::parse(&format!(
                        "unix://{socket}"
                    ))
                    .unwrap(),
                );
                let mut roots = export.temporary_roots().unwrap();
                barrier.wait();
                let started = std::time::Instant::now();
                let builds = BuildRequest::load_stored_builds_many(
                    std::slice::from_ref(&root),
                    &mut export,
                    roots.as_mut(),
                    &targets,
                    StoredBuildLimits::default(),
                )
                .unwrap();
                eprintln!(
                    "real-store concurrent=2 nodes={} workers=8 load_ms={}",
                    builds.len(),
                    started.elapsed().as_millis()
                );
                assert_eq!(builds.len(), 1002);
                builds
            }));
        }
        barrier.wait();
        let results = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(results[0], results[1]);
    });
    eprintln!(
        "real-store concurrent=2 total_ms={} realizations=false",
        started.elapsed().as_millis()
    );
}

#[test]
fn stored_graph_realizations_match_pinned_daemon() {
    let socket = std::env::var("NIX_DAEMON_SOCKET_PATH").unwrap();
    for fixed in [false, true] {
        let authority = if fixed {
            "outputHashAlgo = \"sha256\"; outputHashMode = \"flat\"; outputHash = \"2d711642b726b04401627ca9fbac32f5c8530fb1903cc4db02258717921a4881\";"
        } else {
            ""
        };
        let expression = format!(
            r#"let
          leaf = derivation {{ name = "identity-leaf-{fixed}"; system = builtins.currentSystem; builder = "/bin/sh"; args = [ "-c" "printf x > $out" ]; {authority} }};
          middle = derivation {{ name = "identity-middle-{fixed}"; system = builtins.currentSystem; builder = "/bin/sh"; inherit leaf; args = [ "-c" "printf middle > $out" ]; }};
        in derivation {{ name = "identity-root-{fixed}"; system = builtins.currentSystem; builder = "/bin/sh"; inherit middle; args = [ "-c" "printf root > $out" ]; }}"#
        );
        let instantiated = Command::new("nix-instantiate")
            .args(["--expr", &expression])
            .output()
            .unwrap();
        assert!(instantiated.status.success(), "{instantiated:?}");
        let drv = String::from_utf8(instantiated.stdout)
            .unwrap()
            .trim()
            .to_owned();
        let system = Command::new("nix-instantiate")
            .args(["--eval", "--expr", "builtins.currentSystem"])
            .output()
            .unwrap();
        let system = String::from_utf8(system.stdout).unwrap();
        let targets = [BackendTarget::new(
            "local",
            BackendKind::Local,
            system.trim().trim_matches('"'),
            [] as [&str; 0],
        )
        .unwrap()];
        use telchar::store::export::StoreExportBackend;
        let mut export = telchar::store::export::GatewayStoreExportBackend::new(
            telchar::store::daemon::GatewayStoreEndpoint::parse(&format!("unix://{socket}"))
                .unwrap(),
        );
        let mut roots = export.temporary_roots().unwrap();
        let (_, realizations) = BuildRequest::load_stored_builds_with_realizations(
            &[std::path::PathBuf::from(&drv)],
            &mut export,
            roots.as_mut(),
            &targets,
            StoredBuildLimits::default(),
            &mut |_| Ok(false),
        )
        .unwrap();
        let stream = UnixStream::connect(&socket).unwrap();
        let mut client = WorkerClient::connect(stream).unwrap();
        client
            .set_options(&WorkerOptions {
                verbosity: 0,
                overrides: vec![(b"builders".to_vec(), vec![])],
                ..WorkerOptions::default()
            })
            .unwrap();
        let mut stream = client.into_inner();
        let mut request = Vec::new();
        nix_worker_protocol::write_worker_integer(&mut request, 46);
        nix_worker_protocol::write_worker_integer(&mut request, 1);
        nix_worker_protocol::write_worker_byte_string(
            &mut request,
            format!("{drv}!out").as_bytes(),
        );
        nix_worker_protocol::write_worker_integer(&mut request, 0);
        stream.write_all(&request).unwrap();
        loop {
            match word(&mut stream) {
                nix_worker_protocol::STDERR_LAST => break,
                nix_worker_protocol::STDERR_NEXT => {
                    string(&mut stream);
                }
                nix_worker_protocol::STDERR_START_ACTIVITY => {
                    for _ in 0..3 {
                        word(&mut stream);
                    }
                    string(&mut stream);
                    fields(&mut stream);
                    word(&mut stream);
                }
                nix_worker_protocol::STDERR_STOP_ACTIVITY => {
                    word(&mut stream);
                }
                nix_worker_protocol::STDERR_RESULT => {
                    word(&mut stream);
                    word(&mut stream);
                    fields(&mut stream);
                }
                frame => panic!("unexpected frame {frame:x}"),
            }
        }
        assert_eq!(word(&mut stream), 1);
        string(&mut stream);
        assert!(matches!(word(&mut stream), 0 | 2));
        string(&mut stream);
        for _ in 0..6 {
            word(&mut stream);
        }
        assert_eq!(word(&mut stream), 1);
        let id = String::from_utf8(string(&mut stream)).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&string(&mut stream)).unwrap();
        let actual = &realizations[drv.as_bytes()][0];
        assert_eq!(actual.id(), id, "fixed prerequisite={fixed}");
        assert_eq!(
            actual.path().strip_prefix("/nix/store/").unwrap(),
            value["outPath"].as_str().unwrap()
        );
    }
}

#[test]
fn stored_graph_original_capture_is_byte_exact_optional_and_outside_identity() {
    let socket = std::env::var("NIX_DAEMON_SOCKET_PATH").unwrap();
    for fixed in [false, true] {
        let authority = if fixed {
            "outputHashAlgo = \"sha256\"; outputHashMode = \"flat\"; outputHash = \"2d711642b726b04401627ca9fbac32f5c8530fb1903cc4db02258717921a4881\";"
        } else {
            ""
        };
        let expression = format!(
            r#"let
          leaf = derivation {{ name = "identity-leaf-{fixed}"; system = builtins.currentSystem; builder = "/bin/sh"; args = [ "-c" "printf x > $out" ]; {authority} }};
          middle = derivation {{ name = "identity-middle-{fixed}"; system = builtins.currentSystem; builder = "/bin/sh"; inherit leaf; args = [ "-c" "printf middle > $out" ]; }};
        in derivation {{ name = "identity-root-{fixed}"; system = builtins.currentSystem; builder = "/bin/sh"; inherit middle; args = [ "-c" "printf root > $out" ]; }}"#
        );
        let instantiated = Command::new("nix-instantiate")
            .args(["--expr", &expression])
            .output()
            .unwrap();
        assert!(instantiated.status.success(), "{instantiated:?}");
        let drv = String::from_utf8(instantiated.stdout)
            .unwrap()
            .trim()
            .to_owned();
        let system = Command::new("nix-instantiate")
            .args(["--eval", "--expr", "builtins.currentSystem"])
            .output()
            .unwrap();
        let system = String::from_utf8(system.stdout).unwrap();
        let targets = [BackendTarget::new(
            "local",
            BackendKind::Local,
            system.trim().trim_matches('"'),
            [] as [&str; 0],
        )
        .unwrap()];
        use telchar::store::export::StoreExportBackend;
        let mut export = telchar::store::export::GatewayStoreExportBackend::new(
            telchar::store::daemon::GatewayStoreEndpoint::parse(&format!("unix://{socket}"))
                .unwrap(),
        );
        let mut roots = export.temporary_roots().unwrap();
        let (builds, _, originals) = BuildRequest::load_stored_builds_with_originals(
            &[std::path::PathBuf::from(&drv)],
            &mut export,
            roots.as_mut(),
            &targets,
            StoredBuildLimits::default(),
            &mut |_| Ok(false),
            true,
        )
        .unwrap();
        assert_eq!(originals.len(), builds.len());
        for build in &builds {
            assert_eq!(
                originals[build.derivation_path()],
                std::fs::read(std::str::from_utf8(build.derivation_path()).unwrap()).unwrap()
            );
        }
        let (without_capture, _, originals_off) = BuildRequest::load_stored_builds_with_originals(
            &[std::path::PathBuf::from(&drv)],
            &mut export,
            roots.as_mut(),
            &targets,
            StoredBuildLimits::default(),
            &mut |_| Ok(false),
            false,
        )
        .unwrap();
        assert!(originals_off.is_empty());
        assert_eq!(builds, without_capture);
    }
}
