use std::collections::{BTreeMap, BTreeSet};

use crate::build::BuildRequest;

pub(super) struct BuildGraph {
    pending: BTreeMap<Vec<u8>, BuildRequest>,
    dependencies: BTreeMap<Vec<u8>, BTreeSet<Vec<u8>>>,
    priorities: BTreeMap<Vec<u8>, usize>,
    running: BTreeSet<Vec<u8>>,
    completed: BTreeSet<Vec<u8>>,
}

impl BuildGraph {
    pub(super) fn new(builds: Vec<BuildRequest>, valid: &BTreeSet<Vec<u8>>) -> Self {
        let mut producers = BTreeMap::new();
        // Builds arrive dependency-first; shared outputs retain their earliest producer.
        for build in &builds {
            for (_, output) in build.expected_outputs() {
                producers
                    .entry(output.clone())
                    .or_insert_with(|| build.derivation_path().to_vec());
            }
        }
        let dependencies = builds
            .iter()
            .map(|build| {
                let dependencies = build
                    .input_sources()
                    .iter()
                    .filter_map(|input| producers.get(input).cloned())
                    .collect();
                (build.derivation_path().to_vec(), dependencies)
            })
            .collect::<BTreeMap<_, _>>();
        let priorities = chain_priorities(
            builds.iter().map(|build| build.derivation_path().to_vec()),
            &dependencies,
            valid,
        );
        Self {
            pending: builds
                .into_iter()
                .map(|build| (build.derivation_path().to_vec(), build))
                .collect(),
            dependencies,
            priorities,
            running: BTreeSet::new(),
            completed: BTreeSet::new(),
        }
    }

    pub(super) fn priorities(&self) -> &BTreeMap<Vec<u8>, usize> {
        &self.priorities
    }

    /// Aggregate only: no per-edge dump or work when DEBUG is disabled.
    pub(super) fn debug_readiness(&self, request_id: &str, capacity: usize, stopped: bool) {
        if !tracing::enabled!(tracing::Level::DEBUG) {
            return;
        }
        let ready = self
            .pending
            .keys()
            .filter(|path| self.dependencies[*path].is_subset(&self.completed))
            .count();
        tracing::debug!(
            event = "worker.graph.readiness",
            request_id,
            pending_count = self.pending.len(),
            ready_count = ready,
            blocked_count = self.pending.len() - ready,
            running_count = self.running.len(),
            completed_count = self.completed.len(),
            capacity,
            reason = if self.pending.is_empty() && self.running.is_empty() {
                "complete"
            } else if stopped {
                "stopped"
            } else if self.running.len() >= capacity {
                "session-capacity"
            } else if ready > 0 {
                "dependencies-complete"
            } else {
                "dependencies-pending"
            }
        );
    }

    pub(super) fn next_ready(&mut self) -> Option<BuildRequest> {
        let path = self
            .pending
            .keys()
            .filter(|path| self.dependencies[*path].is_subset(&self.completed))
            .min_by(|left, right| {
                self.priorities[*right]
                    .cmp(&self.priorities[*left])
                    .then_with(|| left.cmp(right))
            })?
            .clone();
        tracing::debug!(event = "worker.graph.node_ready", derivation_path = %String::from_utf8_lossy(&path), priority = self.priorities[&path], reason = "dependencies-complete");
        self.running.insert(path.clone());
        self.pending.remove(&path)
    }

    pub(super) fn complete(&mut self, path: Vec<u8>) {
        self.running.remove(&path);
        self.completed.insert(path);
    }

    pub(super) fn speculative_candidates(&self) -> Vec<(BuildRequest, Vec<Vec<u8>>)> {
        self.pending
            .iter()
            .filter_map(|(path, build)| {
                let unresolved = self.dependencies[path]
                    .difference(&self.completed)
                    .cloned()
                    .collect::<Vec<_>>();
                (!unresolved.is_empty()
                    && unresolved.iter().all(|path| self.running.contains(path)))
                .then(|| (build.clone(), unresolved))
            })
            .collect()
    }

    pub(super) fn start_speculative(&mut self, path: &[u8]) -> Option<BuildRequest> {
        let build = self.pending.remove(path)?;
        tracing::debug!(event = "worker.graph.node_ready", derivation_path = %String::from_utf8_lossy(path), reason = "speculative-placement-ready");
        self.running.insert(path.to_vec());
        Some(build)
    }

    pub(super) fn running(&self) -> usize {
        self.running.len()
    }

    pub(super) fn dependency_failures(
        &mut self,
        failed_outputs: &mut BTreeSet<Vec<u8>>,
    ) -> Vec<BuildRequest> {
        let mut failed = Vec::new();
        loop {
            let paths = self
                .pending
                .iter()
                .filter(|(_, build)| {
                    build
                        .input_sources()
                        .iter()
                        .any(|input| failed_outputs.contains(input))
                })
                .map(|(path, _)| path.clone())
                .collect::<Vec<_>>();
            if paths.is_empty() {
                break;
            }
            for path in paths {
                let build = self.pending.remove(&path).unwrap();
                failed_outputs.extend(
                    build
                        .expected_outputs()
                        .iter()
                        .map(|(_, path)| path.clone()),
                );
                self.completed.insert(path);
                failed.push(build);
            }
        }
        failed
    }

    pub(super) fn report_stall(&self) {
        tracing::warn!(
            event = "worker.graph.stalled",
            pending_nodes = self.pending.len(),
            running_nodes = self.running.len(),
            completed_nodes = self.completed.len(),
            "stored build graph stalled"
        );
        for path in self.pending.keys().take(8) {
            let unresolved = self.dependencies[path]
                .difference(&self.completed)
                .collect::<Vec<_>>();
            for dependency in unresolved.iter().take(8) {
                tracing::warn!(
                    event = "worker.graph.blocked_dependency",
                    derivation_path = %String::from_utf8_lossy(path),
                    dependency_path = %String::from_utf8_lossy(dependency),
                    unresolved_dependencies = unresolved.len(),
                    dependency_pending = self.pending.contains_key(*dependency),
                    dependency_running = self.running.contains(*dependency),
                    self_dependency = path == *dependency,
                    "stored build node waits for dependency"
                );
            }
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.pending.is_empty() && self.running.is_empty()
    }
}

// Mic92's nix-grpc-store (MIT), docs/farm.md, describes longest-chain priority.
fn chain_priorities(
    topological: impl DoubleEndedIterator<Item = Vec<u8>>,
    dependencies: &BTreeMap<Vec<u8>, BTreeSet<Vec<u8>>>,
    valid: &BTreeSet<Vec<u8>>,
) -> BTreeMap<Vec<u8>, usize> {
    let mut priorities = BTreeMap::new();
    for path in topological.rev() {
        let length = *priorities
            .entry(path.clone())
            .or_insert(usize::from(!valid.contains(&path)));
        for dependency in &dependencies[&path] {
            let candidate = length + usize::from(!valid.contains(dependency));
            let priority = priorities.entry(dependency.clone()).or_default();
            *priority = (*priority).max(candidate);
        }
    }
    priorities
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_fixed_output_preserves_bootstrap_dependency_order() {
        use crate::backend::{BackendKind, BackendTarget};
        let backends = [BackendTarget::new(
            "fixture",
            BackendKind::Local,
            "x86_64-linux",
            [] as [&str; 0],
        )
        .unwrap()];
        let shared = "/nix/store/11111111111111111111111111111111-config-sub";
        let bootstrap = "/nix/store/22222222222222222222222222222222-bootstrap";
        let make = |name: &str, output: &str, inputs: &[&str]| {
            let path = format!("/nix/store/33333333333333333333333333333333-{name}.drv");
            let inputs = inputs
                .iter()
                .map(|path| format!("\"{path}\""))
                .collect::<Vec<_>>()
                .join(",");
            let contents = format!(
                "Derive([(\"out\",\"{output}\",\"\",\"\")],[],[{inputs}],\"x86_64-linux\",\"/bin/sh\",[],[(\"out\",\"{output}\")])"
            );
            BuildRequest::from_stored_derivation(path.as_bytes(), contents.as_bytes(), &backends)
                .unwrap()
        };
        let seed = make("seed", shared, &[]);
        let consumer = make("consumer", bootstrap, &[shared]);
        let fetch = make("fetch", shared, &[bootstrap]);
        let expected = [
            seed.derivation_path().to_vec(),
            consumer.derivation_path().to_vec(),
            fetch.derivation_path().to_vec(),
        ];
        let mut graph = BuildGraph::new(vec![seed, consumer, fetch], &BTreeSet::new());
        for path in expected {
            let ready = graph
                .next_ready()
                .expect("bootstrap graph must have a ready node");
            assert_eq!(ready.derivation_path(), path);
            graph.complete(path);
        }
        assert!(graph.is_empty());
    }

    #[test]
    fn shared_dependencies_take_longest_unbuilt_chain() {
        let paths = [
            b"leaf".to_vec(),
            b"middle".to_vec(),
            b"root".to_vec(),
            b"other".to_vec(),
        ];
        let dependencies = BTreeMap::from([
            (paths[0].clone(), BTreeSet::new()),
            (paths[1].clone(), BTreeSet::from([paths[0].clone()])),
            (paths[2].clone(), BTreeSet::from([paths[1].clone()])),
            (paths[3].clone(), BTreeSet::from([paths[0].clone()])),
        ]);
        let priorities =
            chain_priorities(paths.clone().into_iter(), &dependencies, &BTreeSet::new());
        assert_eq!(priorities[&paths[0]], 3);
        assert_eq!(priorities[&paths[1]], 2);
        assert_eq!(priorities[&paths[2]], 1);
        assert_eq!(priorities[&paths[3]], 1);
        let priorities = chain_priorities(
            paths.clone().into_iter(),
            &dependencies,
            &BTreeSet::from([paths[1].clone()]),
        );
        assert_eq!(priorities[&paths[0]], 2);
        assert_eq!(priorities[&paths[1]], 1);
    }
}
