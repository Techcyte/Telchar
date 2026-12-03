use super::graph::{Store, graph, path};
use super::*;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use telchar::service::config::OutputSubstitution;
use telchar::store::export::{StoreExportBackend, StoreExportRequest, TemporaryRoots};
use telchar::store::promotion::RegisteredPathInfo;

struct SharedStore(Arc<Mutex<Store>>);
impl StoreExportBackend for SharedStore {
    fn store_uri(&self) -> &str { "fixture" }
    fn query_path_info(&mut self, path: &Path) -> io::Result<RegisteredPathInfo> {
        self.0.lock().unwrap().query_path_info(path)
    }
    fn export_nar(&mut self, request: &StoreExportRequest, size: u64, sink: &mut dyn io::Write) -> io::Result<()> {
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
fn output(index: usize) -> String { path(index).trim_end_matches(".drv").to_owned() }

fn dependency_realization(policy: OutputSubstitution, allow_substitutes: bool, hit: bool, provisional: bool) -> (Vec<BuildRequest>, Vec<Vec<u8>>, Roots) {
    let mut fixture = graph(3, true);
    let dependency = fixture.0.get_mut(Path::new(&path(1))).unwrap();
    // Rebuild the NAR after changing the recipe, not its registered metadata.
    let contents = format!("Derive([(\"out\",\"{}\",\"\",\"\")],[(\"{}\",[\"out\"])],[],\"x86_64-linux\",\"/bin/sh\",[],[(\"allowSubstitutes\",\"{}\"),(\"out\",\"{}\")])", output(1), path(2), if allow_substitutes { "1" } else { "0" }, output(1));
    *dependency = regular_nar(contents.as_bytes());
    let shared = Arc::new(Mutex::new(fixture));
    let mut store = SharedStore(shared.clone());
    let mut roots = Roots::default();
    let mut fetched = Vec::new();
    let (builds, realizations, _) = BuildRequest::load_stored_builds_with_output_realization(
        &[PathBuf::from(path(0))], &mut store, &mut roots,
        &backends("x86_64-linux", &[]), Default::default(),
        &mut |candidate| Ok(provisional && candidate == output(1).as_bytes()), false,
        &mut |producer, candidate| {
            if !policy.allows_fetch(producer)? { return Ok(false); }
            fetched.push(candidate.to_vec());
            if hit && candidate == output(1).as_bytes() {
                shared.lock().unwrap().0.insert(PathBuf::from(output(1)), regular_nar(b"cached dependency"));
                Ok(true)
            } else { Ok(false) }
        },
    ).unwrap();
    assert_eq!(realizations.len(), builds.len(), "execution pruning preserves realization hashing");
    (builds, fetched, roots)
}

#[test]
fn substituted_dependency_prunes_build_only_ancestor() {
    let (builds, fetched, roots) = dependency_realization(OutputSubstitution::ForceOn, false, true, false);
    assert_eq!(builds.iter().map(|build| build.derivation_path()).collect::<Vec<_>>(), vec![path(0).as_bytes()]);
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
        assert_eq!(builds.len(), expected, "{policy:?}, allowSubstitutes={allowed}");
        if policy == OutputSubstitution::ForceOff { assert!(fetched.is_empty()); }
        if policy == OutputSubstitution::Passthru && !allowed { assert!(!fetched.contains(&output(1).into_bytes())); }
    }
}

#[test]
fn missing_dependency_still_admits_build_only_ancestor() {
    let (builds, _, roots) = dependency_realization(OutputSubstitution::ForceOn, true, false, false);
    assert_eq!(builds.iter().map(|build| build.derivation_path()).collect::<Vec<_>>(), vec![path(2).as_bytes(), path(1).as_bytes(), path(0).as_bytes()]);
    assert!(!roots.0.contains(output(1).as_bytes()));
}

#[test]
fn provisional_dependency_is_not_fetched_or_pruned() {
    let (builds, fetched, roots) = dependency_realization(OutputSubstitution::ForceOn, true, true, true);
    assert_eq!(builds.len(), 3);
    assert!(!fetched.contains(&output(1).into_bytes()));
    assert!(!roots.0.contains(output(1).as_bytes()));
}
