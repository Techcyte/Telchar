use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::*;
use telchar::store::export::{StoreExportBackend, StoreExportRequest, TemporaryRoots};
use telchar::store::promotion::RegisteredPathInfo;

pub(super) struct Store(
    pub(super) BTreeMap<PathBuf, Vec<u8>>,
    usize,
    usize,
    usize,
    Vec<usize>,
    bool,
);

impl StoreExportBackend for Store {
    fn store_uri(&self) -> &str {
        "fixture"
    }

    fn query_path_info(&mut self, path: &Path) -> io::Result<RegisteredPathInfo> {
        self.1 += 1;
        let nar = self
            .0
            .get(path)
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        Ok(RegisteredPathInfo {
            signatures: Vec::new(),
            path: path.to_path_buf(),
            nar_hash: sha2::Sha256::digest(nar).into(),
            nar_size: nar.len() as u64,
            references: Vec::new(),
            deriver: None,
            content_address: None,
        })
    }

    fn query_valid_paths(
        &mut self,
        paths: &[Vec<u8>],
    ) -> io::Result<std::collections::BTreeSet<Vec<u8>>> {
        self.3 += 1;
        Ok(paths
            .iter()
            .filter(|path| {
                self.0
                    .contains_key(Path::new(std::str::from_utf8(path).unwrap()))
            })
            .cloned()
            .collect())
    }

    fn read_derivations(&mut self, paths: &[PathBuf]) -> io::Result<Vec<io::Result<Vec<u8>>>> {
        self.4.push(paths.len());
        Ok(paths
            .iter()
            .take(if self.5 {
                paths.len().saturating_sub(1)
            } else {
                paths.len()
            })
            .map(|path| {
                telchar::store::export::load_stored_derivation(path, 16 * 1024 * 1024, self)
            })
            .collect())
    }

    fn export_nar(
        &mut self,
        request: &StoreExportRequest,
        _: u64,
        sink: &mut dyn io::Write,
    ) -> io::Result<()> {
        self.2 += 1;
        sink.write_all(self.0.get(&request.path).unwrap())
    }
}

struct Roots;
impl TemporaryRoots for Roots {
    fn retain(&mut self, _: &[u8]) -> io::Result<()> {
        Ok(())
    }
}

pub(super) fn path(index: usize) -> String {
    format!("/nix/store/11111111111111111111111111111111-node-{index}.drv")
}

pub(super) fn graph(count: usize, chain: bool) -> Store {
    let mut paths = BTreeMap::new();
    for index in 0..count {
        let inputs = if chain {
            if index + 1 < count {
                vec![index + 1]
            } else {
                Vec::new()
            }
        } else if index == 0 {
            (1..count).collect()
        } else {
            Vec::new()
        };
        let inputs = inputs
            .iter()
            .map(|index| format!("(\"{}\",[\"out\"])", path(*index)))
            .collect::<Vec<_>>()
            .join(",");
        let output = format!("/nix/store/11111111111111111111111111111111-node-{index}");
        let contents = format!(
            "Derive([(\"out\",\"{output}\",\"\",\"\")],[{inputs}],[],\"x86_64-linux\",\"/bin/sh\",[],[(\"out\",\"{output}\")])"
        );
        paths.insert(PathBuf::from(path(index)), regular_nar(contents.as_bytes()));
    }
    Store(paths, 0, 0, 0, Vec::new(), false)
}

fn load(store: &mut Store) -> io::Result<Vec<BuildRequest>> {
    BuildRequest::load_stored_builds(
        Path::new(&path(0)),
        store,
        &mut Roots,
        &backends("x86_64-linux", &[]),
        Default::default(),
    )
}

#[test]
#[ignore = "local graph-loading benchmark; run explicitly with --ignored --nocapture"]
fn measures_shared_graph_loading() {
    for (count, valid_percent) in [(2_500, 0), (2_500, 90), (25_000, 0), (25_000, 90)] {
        let mut store = graph(count, false);
        let shared = format!("(\"{}\",[\"out\"])", path(count - 1));
        for index in 1..count - 1 {
            let output = format!("/nix/store/11111111111111111111111111111111-node-{index}");
            let contents = format!(
                "Derive([(\"out\",\"{output}\",\"\",\"\")],[{shared}],[],\"x86_64-linux\",\"/bin/sh\",[],[(\"out\",\"{output}\")])"
            );
            store
                .0
                .insert(PathBuf::from(path(index)), regular_nar(contents.as_bytes()));
            if index <= (count - 1) * valid_percent / 100 {
                store.0.insert(PathBuf::from(output), regular_nar(b"valid"));
            }
        }
        let mut provisional_queries = 0;
        let started = std::time::Instant::now();
        let (builds, _) = BuildRequest::load_stored_builds_with_realizations(
            &[PathBuf::from(path(0))],
            &mut store,
            &mut Roots,
            &backends("x86_64-linux", &[]),
            telchar::build::StoredBuildLimits::new(50_000, 10_000, 512 * 1024 * 1024).unwrap(),
            &mut |_| {
                provisional_queries += 1;
                Ok(false)
            },
        )
        .unwrap();
        eprintln!(
            "graph nodes={count} edges={} valid_percent={valid_percent} builds={} elapsed_ms={} metadata_queries={} derivation_exports={} provisional_queries={provisional_queries}",
            2 * count - 3,
            builds.len(),
            started.elapsed().as_millis(),
            store.1,
            store.2,
        );
    }
}

#[test]
fn admits_large_shared_graph_with_default_limits() {
    let count = 25_000;
    let mut store = graph(count, false);
    let shared = format!("(\"{}\",[\"out\"])", path(count - 1));
    for index in 1..count - 1 {
        let output = format!("/nix/store/11111111111111111111111111111111-node-{index}");
        let contents = format!(
            "Derive([(\"out\",\"{output}\",\"\",\"\")],[{shared}],[],\"x86_64-linux\",\"/bin/sh\",[],[(\"out\",\"{output}\")])"
        );
        store
            .0
            .insert(PathBuf::from(path(index)), regular_nar(contents.as_bytes()));
    }
    let started = std::time::Instant::now();
    let builds = load(&mut store).unwrap();
    eprintln!(
        "large shared graph: nodes={count} elapsed={:?}",
        started.elapsed()
    );
    let expected = std::iter::once(count - 1)
        .chain(1..count - 1)
        .chain(std::iter::once(0))
        .map(path)
        .collect::<Vec<_>>();
    assert_eq!(
        builds
            .iter()
            .map(|build| build.derivation_path())
            .collect::<Vec<_>>(),
        expected
            .iter()
            .map(|path| path.as_bytes())
            .collect::<Vec<_>>()
    );
}

#[test]
fn admits_deep_graph_with_configured_limits() {
    let count = 5_000;
    let (builds, realizations, _) = BuildRequest::load_stored_builds_with_output_realization(
        &[PathBuf::from(path(0))],
        &mut graph(count, true),
        &mut Roots,
        &backends("x86_64-linux", &[]),
        telchar::build::StoredBuildLimits::new(50_000, 10_000, 512 * 1024 * 1024).unwrap(),
        &mut |_| Ok(false),
        false,
        telchar::service::config::OutputSubstitution::ForceOn,
        &mut |_| Ok(Default::default()),
    )
    .unwrap();
    assert_eq!(realizations.len(), count);
    let expected = (0..count).rev().map(path).collect::<Vec<_>>();
    assert_eq!(
        builds
            .iter()
            .map(|build| build.derivation_path())
            .collect::<Vec<_>>(),
        expected
            .iter()
            .map(|path| path.as_bytes())
            .collect::<Vec<_>>()
    );
}

#[test]
fn rejects_dependency_cycle_before_returning_graph() {
    let mut store = graph(2, true);
    let output = "/nix/store/11111111111111111111111111111111-node-1";
    let contents = format!(
        "Derive([(\"out\",\"{output}\",\"\",\"\")],[(\"{}\",[\"out\"])],[],\"x86_64-linux\",\"/bin/sh\",[],[(\"out\",\"{output}\")])",
        path(0)
    );
    store
        .0
        .insert(PathBuf::from(path(1)), regular_nar(contents.as_bytes()));
    let error = load(&mut store)
        .map(|builds| builds.len())
        .expect_err("cycle rejected");
    assert_eq!(
        telchar::build::stored_load_failure_phase(&error),
        Some(telchar::build::StoredLoadFailurePhase::DependencyCycle)
    );
}

#[test]
fn dependency_read_batches_obey_configured_worker_count() {
    let mut store = graph(20, false);
    let builds = BuildRequest::load_stored_builds(
        Path::new(&path(0)),
        &mut store,
        &mut Roots,
        &backends("x86_64-linux", &[]),
        telchar::build::StoredBuildLimits::default()
            .with_read_workers(3)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(builds.len(), 20);
    assert_eq!(store.4, vec![3, 3, 3, 3, 3, 3, 1]);
}

#[test]
fn rejects_incomplete_dependency_read_batch() {
    let mut store = graph(4, false);
    store.5 = true;
    let error = load(&mut store)
        .map(|builds| builds.len())
        .expect_err("incomplete batch cannot admit graph");
    assert_eq!(
        telchar::build::stored_load_failure_phase(&error),
        Some(telchar::build::StoredLoadFailurePhase::DependencyExport)
    );
}

#[test]
fn wide_valid_frontier_is_batched_without_loading_descendants() {
    let mut store = graph(2_500, false);
    for index in 1..2_500 {
        let output = format!("/nix/store/11111111111111111111111111111111-node-{index}");
        store.0.insert(PathBuf::from(output), regular_nar(b"valid"));
    }
    let builds = load(&mut store).unwrap();
    assert_eq!(builds.len(), 1);
    assert_eq!(store.3, 3);
    assert_eq!(store.2, 2_500);
}

#[test]
fn dependency_failures_follow_input_order_before_later_read_errors() {
    for workers in [1, 8] {
        let mut store = graph(3, false);
        store
            .0
            .insert(PathBuf::from(path(1)), regular_nar(b"malformed"));
        store.0.remove(&PathBuf::from(path(2)));
        let error = BuildRequest::load_stored_builds(
            Path::new(&path(0)),
            &mut store,
            &mut Roots,
            &backends("x86_64-linux", &[]),
            telchar::build::StoredBuildLimits::default()
                .with_read_workers(workers)
                .unwrap(),
        )
        .map(|builds| builds.len())
        .expect_err("malformed first dependency rejected");
        assert_eq!(
            telchar::build::stored_load_failure_phase(&error),
            Some(telchar::build::StoredLoadFailurePhase::DependencyParse),
            "workers={workers}"
        );
    }
}

#[test]
fn selected_output_failure_precedes_later_byte_limit() {
    for workers in [1, 8] {
        let mut store = graph(3, false);
        let output = "/nix/store/11111111111111111111111111111111-node-1";
        let contents = format!(
            "Derive([(\"other\",\"{output}\",\"\",\"\")],[],[],\"x86_64-linux\",\"/bin/sh\",[],[(\"other\",\"{output}\")])"
        );
        store
            .0
            .insert(PathBuf::from(path(1)), regular_nar(contents.as_bytes()));
        let root_bytes = telchar::store::nar::read_regular_nar(
            store.0[&PathBuf::from(path(0))].as_slice(),
            1048576,
        )
        .unwrap()
        .len();
        let limits = telchar::build::StoredBuildLimits::new(
            50_000,
            256,
            (root_bytes + contents.len()) as u64,
        )
        .unwrap()
        .with_read_workers(workers)
        .unwrap();
        let error = BuildRequest::load_stored_builds(
            Path::new(&path(0)),
            &mut store,
            &mut Roots,
            &backends("x86_64-linux", &[]),
            limits,
        )
        .map(|builds| builds.len())
        .expect_err("selected output rejected");
        assert_eq!(
            telchar::build::stored_load_failure_phase(&error),
            Some(telchar::build::StoredLoadFailurePhase::SelectedOutput),
            "workers={workers}"
        );
    }
}

#[test]
fn shared_pending_output_is_checked_once_per_load() {
    let mut store = graph(3, false);
    let output = "/nix/store/11111111111111111111111111111111-node-1";
    let contents = format!(
        "Derive([(\"out\",\"{output}\",\"\",\"\")],[(\"{}\",[\"out\"])],[],\"x86_64-linux\",\"/bin/sh\",[],[(\"out\",\"{output}\")])",
        path(2)
    );
    store
        .0
        .insert(PathBuf::from(path(1)), regular_nar(contents.as_bytes()));
    let mut checks = BTreeMap::<Vec<u8>, usize>::new();
    let (builds, _) = BuildRequest::load_stored_builds_with_realizations(
        &[PathBuf::from(path(0))],
        &mut store,
        &mut Roots,
        &backends("x86_64-linux", &[]),
        Default::default(),
        &mut |output| {
            *checks.entry(output.to_vec()).or_default() += 1;
            Ok(false)
        },
    )
    .unwrap();
    assert_eq!(builds.len(), 3);
    assert_eq!(checks.values().copied().sum::<usize>(), 2);
    assert!(checks.values().all(|count| *count == 1));
}

#[test]
fn shared_valid_output_refreshes_provisional_status() {
    let mut store = graph(3, false);
    let parent_output = "/nix/store/11111111111111111111111111111111-node-1";
    let shared_output = b"/nix/store/11111111111111111111111111111111-node-2";
    let contents = format!(
        "Derive([(\"out\",\"{parent_output}\",\"\",\"\")],[(\"{}\",[\"out\"])],[],\"x86_64-linux\",\"/bin/sh\",[],[(\"out\",\"{parent_output}\")])",
        path(2)
    );
    store
        .0
        .insert(PathBuf::from(path(1)), regular_nar(contents.as_bytes()));
    store.0.insert(
        PathBuf::from(std::str::from_utf8(shared_output).unwrap()),
        regular_nar(b"valid"),
    );
    let mut checks = 0;
    let (builds, _) = BuildRequest::load_stored_builds_with_realizations(
        &[PathBuf::from(path(0))],
        &mut store,
        &mut Roots,
        &backends("x86_64-linux", &[]),
        Default::default(),
        &mut |output| {
            if output == shared_output {
                checks += 1;
                Ok(checks == 2)
            } else {
                Ok(false)
            }
        },
    )
    .unwrap();
    assert_eq!(checks, 2);
    assert_eq!(
        builds
            .iter()
            .map(|build| build.derivation_path())
            .collect::<Vec<_>>(),
        vec![path(1).as_bytes(), path(2).as_bytes(), path(0).as_bytes()]
    );
}

#[test]
fn provisional_gateway_output_remains_a_graph_dependency() {
    let output = PathBuf::from("/nix/store/11111111111111111111111111111111-node-1");
    let mut store = graph(2, true);
    store.0.insert(output.clone(), regular_nar(b"provisional"));
    let (builds, _) = BuildRequest::load_stored_builds_with_realizations(
        &[PathBuf::from(path(0))],
        &mut store,
        &mut Roots,
        &backends("x86_64-linux", &[]),
        Default::default(),
        &mut |path| Ok(path == output.as_os_str().as_encoded_bytes()),
    )
    .expect("graph admits while retaining provisional dependency");
    assert_eq!(builds.len(), 2);
    assert_eq!(builds[0].derivation_path(), path(1).as_bytes());
}

#[test]
fn several_roots_share_graph_order_and_request_limits() {
    let paths = [
        PathBuf::from(path(1)),
        PathBuf::from(path(0)),
        PathBuf::from(path(1)),
    ];
    let load = |store: &mut Store, limits| {
        BuildRequest::load_stored_builds_many(
            &paths,
            store,
            &mut Roots,
            &backends("x86_64-linux", &[]),
            limits,
        )
    };
    let builds = load(&mut graph(3, false), Default::default()).unwrap();
    assert_eq!(
        builds
            .iter()
            .map(|build| build.derivation_path())
            .collect::<Vec<_>>(),
        vec![path(1).as_bytes(), path(2).as_bytes(), path(0).as_bytes()]
    );
    let error = load(
        &mut graph(3, false),
        telchar::build::StoredBuildLimits::new(2, 128, 67108864).unwrap(),
    )
    .unwrap_err();
    assert_eq!(
        telchar::build::stored_load_failure_phase(&error),
        Some(telchar::build::StoredLoadFailurePhase::DependencyNodeLimit)
    );
    let error = load(
        &mut graph(3, true),
        telchar::build::StoredBuildLimits::new(3, 1, 67108864).unwrap(),
    )
    .unwrap_err();
    assert_eq!(
        telchar::build::stored_load_failure_phase(&error),
        Some(telchar::build::StoredLoadFailurePhase::DependencyDepthLimit)
    );
    let mut store = graph(3, false);
    let bytes = store
        .0
        .values()
        .map(|nar| {
            telchar::store::nar::read_regular_nar(nar.as_slice(), 1048576)
                .unwrap()
                .len() as u64
        })
        .sum::<u64>();
    assert_eq!(
        load(
            &mut store,
            telchar::build::StoredBuildLimits::new(3, 128, bytes).unwrap()
        )
        .unwrap()
        .len(),
        3
    );
    let error = load(
        &mut store,
        telchar::build::StoredBuildLimits::new(3, 128, bytes - 1).unwrap(),
    )
    .unwrap_err();
    assert_eq!(
        telchar::build::stored_load_failure_phase(&error),
        Some(telchar::build::StoredLoadFailurePhase::DerivationByteLimit)
    );
}

#[test]
fn configured_limits_control_graph_admission() {
    let root = std::env::temp_dir().join(format!("telchar-graph-config-{}", std::process::id()));
    std::fs::write(&root, "route_trivial_local = false\nmaximum_stored_build_nodes = 2\nmaximum_stored_build_depth = 2\nmaximum_stored_build_bytes = 1048576\n").unwrap();
    let config =
        telchar::service::config::ServiceConfig::load_with_environment(&root, |_| None).unwrap();
    std::fs::remove_file(root).unwrap();
    let limits = config.stored_build_limits();
    let load = |store: &mut Store, limits| {
        BuildRequest::load_stored_builds(
            Path::new(&path(0)),
            store,
            &mut Roots,
            &backends("x86_64-linux", &[]),
            limits,
        )
    };
    assert_eq!(load(&mut graph(2, false), limits).unwrap().len(), 2);
    let error = load(&mut graph(3, false), limits).unwrap_err();
    assert_eq!(
        telchar::build::stored_load_failure_phase(&error)
            .unwrap()
            .as_str(),
        "dependency-node-limit"
    );
    let error = load(
        &mut graph(3, true),
        telchar::build::StoredBuildLimits::new(10, 2, 1048576).unwrap(),
    )
    .unwrap_err();
    assert_eq!(
        telchar::build::stored_load_failure_phase(&error)
            .unwrap()
            .as_str(),
        "dependency-depth-limit"
    );
    let mut store = graph(2, false);
    let bytes = store
        .0
        .values()
        .map(|nar| {
            telchar::store::nar::read_regular_nar(nar.as_slice(), 1048576)
                .unwrap()
                .len() as u64
        })
        .sum::<u64>();
    assert_eq!(
        load(
            &mut store,
            telchar::build::StoredBuildLimits::new(10, 2, bytes).unwrap()
        )
        .unwrap()
        .len(),
        2
    );
    let error = load(
        &mut store,
        telchar::build::StoredBuildLimits::new(10, 2, bytes - 1).unwrap(),
    )
    .unwrap_err();
    assert_eq!(
        telchar::build::stored_load_failure_phase(&error)
            .unwrap()
            .as_str(),
        "derivation-byte-limit"
    );
}

#[derive(Clone)]
struct Capture(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl io::Write for Capture {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn graph_loading_exports_duration_without_path_labels() {
    let name = "graph::graph_loading_exports_duration_without_path_labels";
    if !telchar_test_support::process::is_child(name) {
        let collector = collector::start_collector();
        telchar_test_support::process::assert_success(
            telchar_test_support::process::command(name)
                .env("OTEL_EXPORTER_OTLP_ENDPOINT", collector.endpoint())
                .env("OTEL_EXPORTER_OTLP_PROTOCOL", "grpc")
                .env("RUST_LOG", "info"),
        );
        collector.assert_histogram_attributes("telchar.stored_graph.load.duration", &[], 0.0);
        collector.assert_metric_attributes_are_bounded();
        return;
    }
    let telemetry = telchar_telemetry::Telemetry::initialize("telchar", "test").unwrap();
    assert_eq!(load(&mut graph(3, true)).unwrap().len(), 3);
    telemetry.shutdown();
}

#[test]
fn graph_summaries_report_consumption_and_limits() {
    const CHILD: &str = "TELCHAR_GRAPH_SUMMARY_TEST";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "graph::graph_summaries_report_consumption_and_limits",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "summary subprocess failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let bytes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let writer = Capture(bytes.clone());
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .without_time()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let mut store = graph(3, true);
    let expected_bytes = store
        .0
        .values()
        .map(|nar| {
            telchar::store::nar::read_regular_nar(nar.as_slice(), 1048576)
                .unwrap()
                .len() as u64
        })
        .sum::<u64>();
    tracing::subscriber::with_default(subscriber, || {
        assert_eq!(load(&mut store).unwrap().len(), 3);
        let error = BuildRequest::load_stored_builds(
            Path::new(&path(0)),
            &mut store,
            &mut Roots,
            &backends("x86_64-linux", &[]),
            telchar::build::StoredBuildLimits::new(2, 128, 67108864).unwrap(),
        )
        .unwrap_err();
        assert_eq!(
            telchar::build::stored_load_failure_phase(&error)
                .unwrap()
                .as_str(),
            "dependency-node-limit"
        );
    });
    let logs = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
    let admitted = logs
        .lines()
        .find(|line| line.contains("event=\"gateway.stored_graph.admitted\""))
        .expect("successful admission summary");
    for field in [
        "nodes=3".to_owned(),
        "depth=3".to_owned(),
        format!("derivation_bytes={expected_bytes}"),
        "node_limit=50000".to_owned(),
        "depth_limit=256".to_owned(),
        "byte_limit=536870912".to_owned(),
    ] {
        assert!(admitted.contains(&field), "missing {field}: {admitted}");
    }
    let rejected = logs
        .lines()
        .find(|line| line.contains("event=\"gateway.stored_graph.failed\""))
        .unwrap_or_else(|| panic!("failed admission summary: {logs}"));
    for field in [
        "phase=\"dependency-node-limit\"",
        "nodes=2",
        "depth=2",
        "node_limit=2",
        "depth_limit=128",
        "byte_limit=67108864",
        "derivation_bytes=",
    ] {
        assert!(rejected.contains(field), "missing {field}: {rejected}");
    }
}

#[test]
fn admits_wide_graph_through_node_budget() {
    let builds = load(&mut graph(4096, false)).expect("graph within node budget");
    assert_eq!(builds.len(), 4096);
    assert_eq!(builds.last().unwrap().derivation_path(), path(0).as_bytes());
}

#[test]
fn reports_node_budget_separately_from_parse_failure() {
    let error = BuildRequest::load_stored_builds(
        Path::new(&path(0)),
        &mut graph(4097, false),
        &mut Roots,
        &backends("x86_64-linux", &[]),
        telchar::build::StoredBuildLimits::new(4096, 256, 67108864).unwrap(),
    )
    .map(|builds| builds.len())
    .expect_err("node limit rejects graph");
    assert_eq!(
        telchar::build::stored_load_failure_phase(&error)
            .unwrap()
            .as_str(),
        "dependency-node-limit"
    );
}

#[test]
fn reports_depth_budget_separately_from_parse_failure() {
    assert_eq!(load(&mut graph(128, true)).unwrap().len(), 128);
    let limits = telchar::build::StoredBuildLimits::new(4096, 129, 67108864).unwrap();
    let builds = BuildRequest::load_stored_builds(
        Path::new(&path(0)),
        &mut graph(129, true),
        &mut Roots,
        &backends("x86_64-linux", &[]),
        limits,
    )
    .unwrap();
    assert_eq!(builds.len(), 129);
    let error = BuildRequest::load_stored_builds(
        Path::new(&path(0)),
        &mut graph(130, true),
        &mut Roots,
        &backends("x86_64-linux", &[]),
        limits,
    )
    .unwrap_err();
    assert_eq!(
        telchar::build::stored_load_failure_phase(&error)
            .unwrap()
            .as_str(),
        "dependency-depth-limit"
    );
    assert_eq!(load(&mut graph(256, true)).unwrap().len(), 256);
    let error = load(&mut graph(257, true))
        .map(|builds| builds.len())
        .expect_err("default depth limit rejects graph");
    assert_eq!(
        telchar::build::stored_load_failure_phase(&error)
            .unwrap()
            .as_str(),
        "dependency-depth-limit"
    );
}

#[test]
fn preparation_failures_emit_one_detailed_graph_summary() {
    const CHILD: &str = "TELCHAR_PREPARATION_SUMMARY_TEST";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "graph::preparation_failures_emit_one_detailed_graph_summary",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "summary subprocess failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    use telchar::build::{StoredBuildLimits, StoredLoadFailurePhase, stored_load_failure_phase};
    use telchar::service::config::OutputSubstitution;
    let fixture = graph(3, true);
    let root_bytes = telchar::store::nar::read_regular_nar(
        fixture.0.get(&PathBuf::from(path(0))).unwrap().as_slice(),
        1048576,
    )
    .unwrap()
    .len() as u64;
    for (limits, phase, failed_path, nodes, depth) in [
        (
            StoredBuildLimits::new(2, 128, 67108864).unwrap(),
            StoredLoadFailurePhase::DependencyNodeLimit,
            path(2),
            2,
            2,
        ),
        (
            StoredBuildLimits::new(10, 2, 67108864).unwrap(),
            StoredLoadFailurePhase::DependencyDepthLimit,
            path(2),
            2,
            2,
        ),
        (
            StoredBuildLimits::new(10, 128, root_bytes + 1).unwrap(),
            StoredLoadFailurePhase::DerivationByteLimit,
            path(1),
            0,
            1,
        ),
        (
            StoredBuildLimits::new(10, 128, 10).unwrap(),
            StoredLoadFailurePhase::DerivationByteLimit,
            path(0),
            0,
            1,
        ),
    ] {
        let mut store = graph(3, true);
        let expected_bytes = if phase == StoredLoadFailurePhase::DerivationByteLimit {
            if limits.maximum_bytes() > root_bytes {
                root_bytes
            } else {
                0
            }
        } else {
            store
                .0
                .values()
                .map(|nar| {
                    telchar::store::nar::read_regular_nar(nar.as_slice(), 1048576)
                        .unwrap()
                        .len() as u64
                })
                .sum::<u64>()
        };
        let bytes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let writer = Capture(bytes.clone());
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .without_time()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            let error = BuildRequest::load_stored_builds_with_output_realization(
                &[PathBuf::from(path(0))],
                &mut store,
                &mut Roots,
                &backends("x86_64-linux", &[]),
                limits,
                &mut |_| Ok(false),
                false,
                OutputSubstitution::ForceOn,
                &mut |_| Ok(Default::default()),
            )
            .unwrap_err();
            assert_eq!(stored_load_failure_phase(&error), Some(phase));
        });
        let logs = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
        let summaries = logs
            .lines()
            .filter(|line| line.contains("event=\"gateway.stored_graph.failed\""))
            .collect::<Vec<_>>();
        assert_eq!(summaries.len(), 1, "{logs}");
        for field in [
            format!("phase=\"{}\"", phase.as_str()),
            format!("derivation_path={failed_path}"),
            format!("nodes={nodes}"),
            format!("depth={depth}"),
            format!("node_limit={}", limits.maximum_nodes()),
            format!("depth_limit={}", limits.maximum_depth()),
            format!("byte_limit={}", limits.maximum_bytes()),
            format!("derivation_bytes={expected_bytes}"),
        ] {
            assert!(
                summaries[0].contains(&field),
                "missing {field}: {}",
                summaries[0]
            );
        }
    }
}
