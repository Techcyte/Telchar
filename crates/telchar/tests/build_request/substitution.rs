use super::graph::{Store, graph, path};
use super::*;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use telchar::service::config::OutputSubstitution;
use telchar::store::export::{StoreExportBackend, StoreExportRequest, TemporaryRoots};
use telchar::store::promotion::RegisteredPathInfo;

struct SharedStore(Arc<Mutex<Store>>);
impl StoreExportBackend for SharedStore {
    fn store_uri(&self) -> &str {
        "fixture"
    }
    fn query_path_info(&mut self, path: &Path) -> io::Result<RegisteredPathInfo> {
        self.0.lock().unwrap().query_path_info(path)
    }
    fn query_valid_paths(&mut self, paths: &[Vec<u8>]) -> io::Result<BTreeSet<Vec<u8>>> {
        self.0.lock().unwrap().query_valid_paths(paths)
    }
    fn read_derivations(&mut self, paths: &[PathBuf]) -> io::Result<Vec<io::Result<Vec<u8>>>> {
        self.0.lock().unwrap().read_derivations(paths)
    }
    fn export_nar(
        &mut self,
        request: &StoreExportRequest,
        size: u64,
        sink: &mut dyn io::Write,
    ) -> io::Result<()> {
        self.0.lock().unwrap().export_nar(request, size, sink)
    }
}
#[derive(Default)]
struct Roots(BTreeSet<Vec<u8>>);
impl TemporaryRoots for Roots {
    fn retain(&mut self, path: &[u8]) -> io::Result<()> {
        self.0.insert(path.to_vec());
        Ok(())
    }
}
fn realize_each(
    mut realize: impl FnMut(&[u8]) -> io::Result<bool>,
) -> impl FnMut(&[Vec<u8>]) -> io::Result<BTreeSet<Vec<u8>>> {
    move |paths| {
        paths
            .iter()
            .filter_map(|path| match realize(path) {
                Ok(true) => Some(Ok(path.clone())),
                Ok(false) => None,
                Err(error) => Some(Err(error)),
            })
            .collect()
    }
}

fn output(index: usize) -> String {
    path(index).trim_end_matches(".drv").to_owned()
}

fn dependency_realization(
    policy: OutputSubstitution,
    allow_substitutes: bool,
    hit: bool,
    provisional: bool,
) -> (Vec<BuildRequest>, Vec<Vec<u8>>, Roots) {
    let mut fixture = graph(3, true);
    let dependency = fixture.0.get_mut(Path::new(&path(1))).unwrap();
    let contents = format!(
        "Derive([(\"out\",\"{}\",\"\",\"\")],[(\"{}\",[\"out\"])],[],\"x86_64-linux\",\"/bin/sh\",[],[(\"allowSubstitutes\",\"{}\"),(\"out\",\"{}\")])",
        output(1),
        path(2),
        if allow_substitutes { "1" } else { "0" },
        output(1)
    );
    *dependency = regular_nar(contents.as_bytes());
    let shared = Arc::new(Mutex::new(fixture));
    let mut store = SharedStore(shared.clone());
    let mut roots = Roots::default();
    let mut fetched = Vec::new();
    let (builds, realizations, _) = BuildRequest::load_stored_builds_with_output_realization(
        &[PathBuf::from(path(0))],
        &mut store,
        &mut roots,
        &backends("x86_64-linux", &[]),
        Default::default(),
        &mut |candidate| Ok(provisional && candidate == output(1).as_bytes()),
        false,
        policy,
        &mut realize_each(|candidate| {
            fetched.push(candidate.to_vec());
            if hit && candidate == output(1).as_bytes() {
                shared
                    .lock()
                    .unwrap()
                    .0
                    .insert(PathBuf::from(output(1)), regular_nar(b"cached dependency"));
                Ok(true)
            } else {
                Ok(false)
            }
        }),
    )
    .unwrap();
    assert_eq!(
        realizations.len(),
        builds.len(),
        "execution pruning preserves realization hashing"
    );
    (builds, fetched, roots)
}

#[test]
fn dependency_realization_is_rooted_before_gc_handoff() {
    struct SharedRoots(Arc<Mutex<BTreeSet<Vec<u8>>>>);
    impl TemporaryRoots for SharedRoots {
        fn retain(&mut self, path: &[u8]) -> io::Result<()> {
            self.0.lock().unwrap().insert(path.to_vec());
            Ok(())
        }
    }

    let shared = Arc::new(Mutex::new(graph(3, true)));
    let retained = Arc::new(Mutex::new(BTreeSet::new()));
    let mut rooted_at_realization = false;
    let (builds, _, _) = BuildRequest::load_stored_builds_with_output_realization(
        &[PathBuf::from(path(0))],
        &mut SharedStore(shared.clone()),
        &mut SharedRoots(retained.clone()),
        &backends("x86_64-linux", &[]),
        Default::default(),
        &mut |_| Ok(false),
        false,
        OutputSubstitution::ForceOn,
        &mut realize_each(|candidate| {
            if candidate != output(1).as_bytes() {
                return Ok(false);
            }
            let candidate_path = PathBuf::from(std::str::from_utf8(candidate).unwrap());
            let mut store = shared.lock().unwrap();
            store
                .0
                .insert(candidate_path.clone(), regular_nar(b"cached"));
            // Model GC after the substitution connection closes, before validity checking.
            rooted_at_realization = retained.lock().unwrap().contains(candidate);
            if !rooted_at_realization {
                store.0.remove(&candidate_path);
            }
            Ok(true)
        }),
    )
    .unwrap();
    assert!(
        rooted_at_realization,
        "realization must inherit the graph's temporary root"
    );
    assert_eq!(
        builds.len(),
        1,
        "GC handoff must not expand cached prerequisites"
    );
    assert!(shared.lock().unwrap().0.contains_key(Path::new(&output(1))));
}

#[test]
fn substituted_dependency_prunes_build_only_ancestor() {
    let (builds, fetched, roots) =
        dependency_realization(OutputSubstitution::ForceOn, false, true, false);
    assert_eq!(
        builds
            .iter()
            .map(|build| build.derivation_path())
            .collect::<Vec<_>>(),
        vec![path(0).as_bytes()]
    );
    assert_eq!(fetched, vec![output(1).into_bytes()]);
    assert!(roots.0.contains(output(1).as_bytes()));
    assert!(!roots.0.contains(output(2).as_bytes()));
    assert_eq!(builds[0].input_sources(), &[output(1).into_bytes()]);
}

#[test]
fn dependency_substitution_honors_producer_policy() {
    for (policy, allowed, expected) in [
        (OutputSubstitution::ForceOn, false, 1),
        (OutputSubstitution::Passthru, true, 1),
        (OutputSubstitution::Passthru, false, 3),
        (OutputSubstitution::ForceOff, true, 3),
    ] {
        let (builds, fetched, _) = dependency_realization(policy, allowed, true, false);
        assert_eq!(
            builds.len(),
            expected,
            "{policy:?}, allowSubstitutes={allowed}"
        );
        if policy == OutputSubstitution::ForceOff {
            assert!(fetched.is_empty());
        }
        if policy == OutputSubstitution::Passthru && !allowed {
            assert!(!fetched.contains(&output(1).into_bytes()));
        }
    }
}

#[test]
fn missing_dependency_still_admits_build_only_ancestor() {
    let (builds, _, roots) =
        dependency_realization(OutputSubstitution::ForceOn, true, false, false);
    assert_eq!(
        builds
            .iter()
            .map(|build| build.derivation_path())
            .collect::<Vec<_>>(),
        vec![path(2).as_bytes(), path(1).as_bytes(), path(0).as_bytes()]
    );
    assert!(
        roots.0.contains(output(1).as_bytes()),
        "attempted fetch remains protected for the graph lifetime even on a miss"
    );
}

#[test]
fn provisional_dependency_is_not_fetched_or_pruned() {
    let (builds, fetched, roots) =
        dependency_realization(OutputSubstitution::ForceOn, true, true, true);
    assert_eq!(builds.len(), 3);
    assert!(!fetched.contains(&output(1).into_bytes()));
    assert!(!roots.0.contains(output(1).as_bytes()));
}

#[test]
fn selected_output_realization_does_not_fetch_unselected_outputs() {
    let mut fixture = graph(3, true);
    let selected = output(1);
    let other = format!("{selected}-dev");
    let contents = format!(
        "Derive([(\"dev\",\"{other}\",\"\",\"\"),(\"out\",\"{selected}\",\"\",\"\")],[(\"{}\",[\"out\"])],[],\"x86_64-linux\",\"/bin/sh\",[],[(\"dev\",\"{other}\"),(\"out\",\"{selected}\")])",
        path(2)
    );
    fixture
        .0
        .insert(PathBuf::from(path(1)), regular_nar(contents.as_bytes()));
    let shared = Arc::new(Mutex::new(fixture));
    let mut fetched = Vec::new();
    let (builds, _, _) = BuildRequest::load_stored_builds_with_output_realization(
        &[PathBuf::from(path(0))],
        &mut SharedStore(shared.clone()),
        &mut Roots::default(),
        &backends("x86_64-linux", &[]),
        Default::default(),
        &mut |_| Ok(false),
        false,
        OutputSubstitution::ForceOn,
        &mut realize_each(|candidate| {
            fetched.push(candidate.to_vec());
            shared.lock().unwrap().0.insert(
                PathBuf::from(std::str::from_utf8(candidate).unwrap()),
                regular_nar(b"selected"),
            );
            Ok(true)
        }),
    )
    .unwrap();
    assert_eq!(builds.len(), 1);
    assert_eq!(fetched, vec![selected.into_bytes()]);
    assert!(!shared.lock().unwrap().0.contains_key(Path::new(&other)));
}

#[test]
fn realization_requires_registration_and_nonprovisional_recheck() {
    for registered in [false, true] {
        let shared = Arc::new(Mutex::new(graph(3, true)));
        let became_provisional = std::cell::Cell::new(false);
        let (builds, _, _) = BuildRequest::load_stored_builds_with_output_realization(
            &[PathBuf::from(path(0))],
            &mut SharedStore(shared.clone()),
            &mut Roots::default(),
            &backends("x86_64-linux", &[]),
            Default::default(),
            &mut |candidate| Ok(became_provisional.get() && candidate == output(1).as_bytes()),
            false,
            OutputSubstitution::ForceOn,
            &mut realize_each(|candidate| {
                if candidate == output(1).as_bytes() && registered {
                    shared
                        .lock()
                        .unwrap()
                        .0
                        .insert(PathBuf::from(output(1)), regular_nar(b"provisional"));
                    became_provisional.set(true);
                }
                Ok(true)
            }),
        )
        .unwrap();
        assert_eq!(builds.len(), 3);
    }
}

#[test]
fn substituted_fixed_output_with_wrong_content_fails_closed() {
    let mut fixture = graph(2, true);
    let selected = output(1);
    let contents = format!(
        "Derive([(\"out\",\"{selected}\",\"sha256\",\"{}\")],[],[],\"x86_64-linux\",\"/bin/sh\",[],[(\"out\",\"{selected}\")])",
        "00".repeat(32)
    );
    fixture
        .0
        .insert(PathBuf::from(path(1)), regular_nar(contents.as_bytes()));
    let shared = Arc::new(Mutex::new(fixture));
    let error = BuildRequest::load_stored_builds_with_output_realization(
        &[PathBuf::from(path(0))],
        &mut SharedStore(shared.clone()),
        &mut Roots::default(),
        &backends("x86_64-linux", &[]),
        Default::default(),
        &mut |_| Ok(false),
        false,
        OutputSubstitution::ForceOn,
        &mut realize_each(|_| {
            shared
                .lock()
                .unwrap()
                .0
                .insert(PathBuf::from(&selected), regular_nar(b"wrong content"));
            Ok(true)
        }),
    )
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
}

#[test]
fn wide_cold_graph_batches_selected_output_realization() {
    let shared = Arc::new(Mutex::new(graph(5_000, false)));
    let mut calls = 0;
    let mut fetched = BTreeSet::new();
    let started = std::time::Instant::now();
    let (builds, realizations, _) = BuildRequest::load_stored_builds_with_output_realization(
        &[PathBuf::from(path(0))],
        &mut SharedStore(shared),
        &mut Roots::default(),
        &backends("x86_64-linux", &[]),
        Default::default(),
        &mut |_| Ok(false),
        false,
        OutputSubstitution::ForceOn,
        &mut |candidates| {
            calls += 1;
            assert!(candidates.len() <= 8);
            for candidate in candidates {
                assert!(
                    fetched.insert(candidate.clone()),
                    "selected paths deduplicate"
                );
            }
            Ok(BTreeSet::new())
        },
    )
    .unwrap();
    eprintln!(
        "wide cold graph: nodes={} calls={calls} paths={} elapsed_ms={}",
        builds.len(),
        fetched.len(),
        started.elapsed().as_millis()
    );
    assert_eq!(builds.len(), 5_000);
    assert_eq!(realizations.len(), 5_000);
    assert_eq!(fetched.len(), 4_999);
    assert!(
        calls <= 625,
        "wide selected frontier must use bounded native batches, got {calls} calls"
    );
}

#[test]
fn measures_wide_graph_realization_with_simulated_cache_latency() {
    // The wait models a 1ms cache round trip, not Nix or production latency.
    // Timing is diagnostic only; operation-count tests enforce the contract.
    for mostly_valid in [false, true] {
        let mut fixture = graph(5_000, false);
        if mostly_valid {
            for index in 1..4_951 {
                fixture
                    .0
                    .insert(PathBuf::from(output(index)), regular_nar(b"present"));
            }
        }
        let mut calls = 0;
        let mut paths = 0;
        let started = std::time::Instant::now();
        let (builds, _, _) = BuildRequest::load_stored_builds_with_output_realization(
            &[PathBuf::from(path(0))],
            &mut fixture,
            &mut Roots::default(),
            &backends("x86_64-linux", &[]),
            Default::default(),
            &mut |_| Ok(false),
            false,
            OutputSubstitution::ForceOn,
            &mut |candidates| {
                calls += 1;
                paths += candidates.len();
                let mutex = Mutex::new(());
                let _wait = std::sync::Condvar::new()
                    .wait_timeout(mutex.lock().unwrap(), Duration::from_millis(1))
                    .unwrap();
                Ok(BTreeSet::new())
            },
        )
        .unwrap();
        assert_eq!(builds.len(), if mostly_valid { 50 } else { 5_000 });
        eprintln!(
            "simulated_cache_round_trip_ms=1 mostly_valid={mostly_valid} nodes=5000 calls={calls} selected_paths={paths} peak_concurrency=1 elapsed_ms={}",
            started.elapsed().as_millis()
        );
    }
}

#[test]
fn wide_cold_graph_bounds_native_cache_connections() {
    use nix_worker_protocol::{CLIENT_WORKER_MAGIC, SERVER_WORKER_MAGIC, STDERR_LAST};
    use std::io::{Read, Write};
    use telchar::store::substitution::{GatewayStoreSubstitution, StoreSubstitutionBackend};
    fn integer(input: &mut impl Read) -> u64 {
        let mut bytes = [0; 8];
        input.read_exact(&mut bytes).unwrap();
        u64::from_le_bytes(bytes)
    }
    fn number(output: &mut impl Write, value: u64) {
        output.write_all(&value.to_le_bytes()).unwrap();
    }
    fn string(output: &mut impl Write, bytes: &[u8]) {
        number(output, bytes.len() as u64);
        output.write_all(bytes).unwrap();
        output
            .write_all(&vec![0; (8 - bytes.len() % 8) % 8])
            .unwrap();
    }
    fn paths(input: &mut impl Read) -> Vec<Vec<u8>> {
        (0..integer(input))
            .map(|_| {
                let length = integer(input) as usize;
                let mut bytes = vec![0; length];
                input.read_exact(&mut bytes).unwrap();
                input
                    .read_exact(&mut vec![0; (8 - length % 8) % 8])
                    .unwrap();
                bytes
            })
            .collect()
    }
    let root = tempfile::tempdir().unwrap();
    let socket = root.path().join("cache.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let server = std::thread::spawn(move || {
        let mut queried = BTreeSet::new();
        let mut handshakes = 0;
        while queried.len() < 4_999 {
            let (mut stream, _) = listener.accept().unwrap();
            handshakes += 1;
            assert_eq!(integer(&mut stream), CLIENT_WORKER_MAGIC);
            let version = integer(&mut stream);
            number(&mut stream, SERVER_WORKER_MAGIC);
            number(&mut stream, version);
            stream.flush().unwrap();
            assert_eq!(integer(&mut stream), 0);
            number(&mut stream, 0);
            stream.flush().unwrap();
            assert_eq!(integer(&mut stream), 0);
            assert_eq!(integer(&mut stream), 0);
            string(&mut stream, b"2.34.8");
            number(&mut stream, 1);
            number(&mut stream, STDERR_LAST);
            stream.flush().unwrap();
            assert_eq!(integer(&mut stream), 40);
            let batch = paths(&mut stream);
            assert!((1..=8).contains(&batch.len()));
            assert!(batch.iter().all(|path| queried.insert(path.clone())));
            number(&mut stream, STDERR_LAST);
            number(&mut stream, 0);
            number(&mut stream, 0);
            number(&mut stream, batch.len() as u64);
            for path in &batch {
                string(&mut stream, path);
            }
            number(&mut stream, 0);
            number(&mut stream, 0);
            stream.flush().unwrap();
            assert_eq!(integer(&mut stream), 31);
            assert_eq!(paths(&mut stream), batch);
            assert_eq!(integer(&mut stream), 0);
            number(&mut stream, STDERR_LAST);
            number(&mut stream, 0);
            stream.flush().unwrap();
        }
        (handshakes, queried.len())
    });
    let endpoint =
        telchar::store::GatewayStoreEndpoint::parse(&format!("unix://{}", socket.display()))
            .unwrap();
    let mut substitution = GatewayStoreSubstitution::new(endpoint);
    let started = std::time::Instant::now();
    let (builds, _, _) = BuildRequest::load_stored_builds_with_output_realization(
        &[PathBuf::from(path(0))],
        &mut graph(5_000, false),
        &mut Roots::default(),
        &backends("x86_64-linux", &[]),
        Default::default(),
        &mut |_| Ok(false),
        false,
        OutputSubstitution::ForceOn,
        &mut |paths| {
            substitution.realize_outputs(paths).map(|result| {
                assert!(result.failure.is_none());
                result.valid
            })
        },
    )
    .unwrap();
    assert_eq!(builds.len(), 5_000);
    assert_eq!(server.join().unwrap(), (625, 4_999));
    eprintln!(
        "native wide cold graph: nodes=5000 handshakes=625 selected_paths=4999 peak_connections=1 elapsed_ms={}",
        started.elapsed().as_millis()
    );
}

#[test]
fn breadth_cache_preparation_preserves_dfs_order_and_rejects_cycles_and_limits() {
    use telchar::build::{StoredBuildLimits, StoredLoadFailurePhase, stored_load_failure_phase};
    let mut fixture = graph(7, false);
    for (index, children) in [(0, vec![1, 2]), (1, vec![3, 4]), (2, vec![5, 6])] {
        let inputs = children
            .iter()
            .map(|child| format!("(\"{}\",[\"out\"])", path(*child)))
            .collect::<Vec<_>>()
            .join(",");
        let output = output(index);
        fixture.0.insert(PathBuf::from(path(index)), regular_nar(format!("Derive([(\"out\",\"{output}\",\"\",\"\")],[{inputs}],[],\"x86_64-linux\",\"/bin/sh\",[],[(\"out\",\"{output}\")])").as_bytes()));
    }
    let mut fetched = BTreeSet::new();
    let (builds, _, _) = BuildRequest::load_stored_builds_with_output_realization(
        &[PathBuf::from(path(0))],
        &mut fixture,
        &mut Roots::default(),
        &backends("x86_64-linux", &[]),
        Default::default(),
        &mut |_| Ok(false),
        false,
        OutputSubstitution::ForceOn,
        &mut |paths| {
            fetched.extend(paths.iter().cloned());
            Ok(BTreeSet::new())
        },
    )
    .unwrap();
    assert_eq!(
        builds
            .iter()
            .map(|build| build.derivation_path().to_vec())
            .collect::<Vec<_>>(),
        [3, 4, 1, 5, 6, 2, 0].map(|index| path(index).into_bytes())
    );
    assert_eq!(fetched.len(), 6);
    for (limits, phase) in [
        (
            StoredBuildLimits::new(3, 20, 1_000_000).unwrap(),
            StoredLoadFailurePhase::DependencyNodeLimit,
        ),
        (
            StoredBuildLimits::new(20, 2, 1_000_000).unwrap(),
            StoredLoadFailurePhase::DependencyDepthLimit,
        ),
        (
            StoredBuildLimits::new(20, 20, 10).unwrap(),
            StoredLoadFailurePhase::DerivationByteLimit,
        ),
    ] {
        let error = BuildRequest::load_stored_builds_with_output_realization(
            &[PathBuf::from(path(0))],
            &mut fixture,
            &mut Roots::default(),
            &backends("x86_64-linux", &[]),
            limits,
            &mut |_| Ok(false),
            false,
            OutputSubstitution::ForceOn,
            &mut |_| Ok(BTreeSet::new()),
        )
        .unwrap_err();
        assert_eq!(stored_load_failure_phase(&error), Some(phase));
    }
    let output = output(6);
    fixture.0.insert(PathBuf::from(path(6)), regular_nar(format!("Derive([(\"out\",\"{output}\",\"\",\"\")],[(\"{}\",[\"out\"])],[],\"x86_64-linux\",\"/bin/sh\",[],[(\"out\",\"{output}\")])", path(0)).as_bytes()));
    let error = BuildRequest::load_stored_builds_with_output_realization(
        &[PathBuf::from(path(0))],
        &mut fixture,
        &mut Roots::default(),
        &backends("x86_64-linux", &[]),
        Default::default(),
        &mut |_| Ok(false),
        false,
        OutputSubstitution::ForceOn,
        &mut |_| Ok(BTreeSet::new()),
    )
    .unwrap_err();
    assert_eq!(
        stored_load_failure_phase(&error),
        Some(StoredLoadFailurePhase::DependencyCycle)
    );
}

#[test]
fn known_cycle_stops_unrelated_frontier_expansion_but_cached_edges_prune_cycles() {
    use telchar::build::{StoredLoadFailurePhase, stored_load_failure_phase};
    struct ReadLog {
        store: SharedStore,
        reads: Vec<PathBuf>,
    }
    impl StoreExportBackend for ReadLog {
        fn store_uri(&self) -> &str {
            self.store.store_uri()
        }
        fn query_path_info(&mut self, path: &Path) -> io::Result<RegisteredPathInfo> {
            self.store.query_path_info(path)
        }
        fn query_valid_paths(&mut self, paths: &[Vec<u8>]) -> io::Result<BTreeSet<Vec<u8>>> {
            self.store.query_valid_paths(paths)
        }
        fn read_derivations(&mut self, paths: &[PathBuf]) -> io::Result<Vec<io::Result<Vec<u8>>>> {
            self.reads.extend_from_slice(paths);
            self.store.read_derivations(paths)
        }
        fn export_nar(
            &mut self,
            request: &StoreExportRequest,
            size: u64,
            sink: &mut dyn io::Write,
        ) -> io::Result<()> {
            self.store.export_nar(request, size, sink)
        }
    }
    // R -> [A, B], A -> R; B's descendants must not be expanded after A -> R misses.
    for cached in [false, true] {
        let mut fixture = graph(63, false);
        for index in 0..63 {
            let children = match index {
                0 => vec![1, 2],
                1 => vec![0],
                n if n * 2 + 2 < 63 => vec![n * 2 + 1, n * 2 + 2],
                _ => vec![],
            };
            let inputs = children
                .iter()
                .map(|child| format!("(\"{}\",[\"out\"])", path(*child)))
                .collect::<Vec<_>>()
                .join(",");
            let output = output(index);
            let (algorithm, hash) = if cached && index == 1 {
                (
                    "sha256",
                    sha2::Sha256::digest(b"cached A")
                        .iter()
                        .map(|byte| format!("{byte:02x}"))
                        .collect::<String>(),
                )
            } else {
                ("", String::new())
            };
            fixture.0.insert(PathBuf::from(path(index)), regular_nar(format!("Derive([(\"out\",\"{output}\",\"{algorithm}\",\"{hash}\")],[{inputs}],[],\"x86_64-linux\",\"/bin/sh\",[],[(\"out\",\"{output}\")])").as_bytes()));
        }
        let shared = Arc::new(Mutex::new(fixture));
        let mut fetched = BTreeSet::new();
        let mut roots = Roots::default();
        let mut store = ReadLog {
            store: SharedStore(shared.clone()),
            reads: Vec::new(),
        };
        let result = BuildRequest::load_stored_builds_with_output_realization(
            &[PathBuf::from(path(0))],
            &mut store,
            &mut roots,
            &backends("x86_64-linux", &[]),
            Default::default(),
            &mut |_| Ok(false),
            false,
            OutputSubstitution::ForceOn,
            &mut |paths| {
                fetched.extend(paths.iter().cloned());
                if cached && paths.contains(&output(1).into_bytes()) {
                    shared
                        .lock()
                        .unwrap()
                        .0
                        .insert(PathBuf::from(output(1)), regular_nar(b"cached A"));
                    Ok(BTreeSet::from([output(1).into_bytes()]))
                } else {
                    Ok(BTreeSet::new())
                }
            },
        );
        if cached {
            assert!(
                result.is_ok(),
                "valid A must prune the cyclic edge: {result:?}"
            );
            assert!(!fetched.contains(output(0).as_bytes()));
        } else {
            assert_eq!(
                stored_load_failure_phase(&result.unwrap_err()),
                Some(StoredLoadFailurePhase::DependencyCycle)
            );
            assert!(
                fetched.contains(output(0).as_bytes()),
                "cycle edge was checked"
            );
            assert!(
                !store.reads.contains(&PathBuf::from(path(11))),
                "deep B derivation was read after the cycle was known"
            );
            assert!(
                !fetched.contains(output(11).as_bytes()),
                "cache probes expanded B after the cycle was known"
            );
            assert!(
                !roots.0.contains(path(5).as_bytes()),
                "B's child was visited after the cycle was known"
            );
        }
    }
}

#[test]
fn wrong_content_summary_identifies_output_producer_not_last_input() {
    const CHILD: &str = "TELCHAR_OUTPUT_PROVENANCE_TEST";
    if std::env::var_os(CHILD).is_none() {
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "substitution::wrong_content_summary_identifies_output_producer_not_last_input",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        return;
    }
    #[derive(Clone)]
    struct Capture(Arc<Mutex<Vec<u8>>>);
    impl io::Write for Capture {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    for batch_failure in [false, true] {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let writer = Capture(bytes.clone());
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .with_writer(move || writer.clone())
            .finish();
        let mut fixture = graph(3, false);
        for index in [1, 2] {
            let selected = output(index);
            fixture.0.insert(PathBuf::from(path(index)), regular_nar(format!(
                "Derive([(\"out\",\"{selected}\",\"sha256\",\"{}\")],[],[],\"x86_64-linux\",\"/bin/sh\",[],[(\"out\",\"{selected}\")])", "00".repeat(32)).as_bytes()));
        }
        let shared = Arc::new(Mutex::new(fixture));
        tracing::subscriber::with_default(subscriber, || {
            let error = BuildRequest::load_stored_builds_with_output_realization(
                &[PathBuf::from(path(0))],
                &mut SharedStore(shared.clone()),
                &mut Roots::default(),
                &backends("x86_64-linux", &[]),
                Default::default(),
                &mut |_| Ok(false),
                false,
                OutputSubstitution::ForceOn,
                &mut |paths| {
                    if batch_failure {
                        return Err(io::Error::other("batch transport failed"));
                    }
                    for output in paths {
                        shared.lock().unwrap().0.insert(
                            PathBuf::from(std::str::from_utf8(output).unwrap()),
                            regular_nar(b"wrong content"),
                        );
                    }
                    Ok(paths.iter().cloned().collect())
                },
            )
            .unwrap_err();
            if !batch_failure {
                assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            }
        });
        let logs = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
        let summaries = logs
            .lines()
            .filter(|line| line.contains("event=\"gateway.stored_graph.failed\""))
            .collect::<Vec<_>>();
        assert_eq!(summaries.len(), 1, "{logs}");
        let expected = if batch_failure {
            "unknown-output-batch".to_owned()
        } else {
            path(1)
        };
        assert!(
            summaries[0].contains(&format!("derivation_path={expected}")),
            "{}",
            summaries[0]
        );
        assert!(
            !summaries[0].contains(&format!("derivation_path={}", path(2))),
            "{}",
            summaries[0]
        );
    }
}
