//! Validates worker BuildDerivation requests and derives the bounded semantic identity used for shared builds.

use std::collections::BTreeSet;
use std::fmt;
use std::io;

use nix_worker_protocol::BuildDerivationRequest;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::backend::BackendTarget;

mod derivation;
#[cfg(test)]
mod identity_tests;
mod outputs;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StoredBuildLimits {
    maximum_nodes: usize,
    maximum_depth: usize,
    maximum_bytes: u64,
    read_workers: usize,
}

impl StoredBuildLimits {
    pub fn new(maximum_nodes: usize, maximum_depth: usize, maximum_bytes: u64) -> io::Result<Self> {
        if maximum_nodes == 0 || maximum_depth == 0 || maximum_bytes == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "stored build limits require positive nodes, depth, and bytes",
            ));
        }
        Ok(Self {
            maximum_nodes,
            maximum_depth,
            maximum_bytes,
            read_workers: 8,
        })
    }

    pub fn with_read_workers(mut self, read_workers: usize) -> io::Result<Self> {
        if read_workers == 0 || read_workers > 64 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "stored graph read workers must be between 1 and 64",
            ));
        }
        self.read_workers = read_workers;
        Ok(self)
    }

    pub fn read_workers(self) -> usize {
        self.read_workers
    }

    pub fn maximum_nodes(self) -> usize {
        self.maximum_nodes
    }
    pub fn maximum_depth(self) -> usize {
        self.maximum_depth
    }
    pub fn maximum_bytes(self) -> u64 {
        self.maximum_bytes
    }
}

impl Default for StoredBuildLimits {
    fn default() -> Self {
        Self {
            maximum_nodes: 50_000,
            maximum_depth: 256,
            maximum_bytes: 512 * 1024 * 1024,
            read_workers: 8,
        }
    }
}

const MAXIMUM_REQUIRED_SYSTEM_FEATURES: usize = 64;
const MAXIMUM_REQUIRED_SYSTEM_FEATURE_BYTES: usize = 64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StoredLoadFailurePhase {
    RootExport,
    RootAdmission,
    RootParse,
    DependencyRealization,
    DependencyPath,
    DependencyExport,
    DependencyParse,
    DependencyNodeLimit,
    DependencyDepthLimit,
    DependencyCycle,
    DerivationByteLimit,
    SelectedOutput,
    FinalValidation,
}

impl StoredLoadFailurePhase {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RootExport => "root-export",
            Self::RootAdmission => "root-admission",
            Self::RootParse => "root-parse",
            Self::DependencyRealization => "dependency-realization",
            Self::DependencyPath => "dependency-path",
            Self::DependencyExport => "dependency-export",
            Self::DependencyParse => "dependency-parse",
            Self::DependencyNodeLimit => "dependency-node-limit",
            Self::DependencyDepthLimit => "dependency-depth-limit",
            Self::DependencyCycle => "dependency-cycle",
            Self::DerivationByteLimit => "derivation-byte-limit",
            Self::SelectedOutput => "selected-output",
            Self::FinalValidation => "final-validation",
        }
    }
}

#[derive(Debug)]
struct StoredLoadFailure {
    phase: StoredLoadFailurePhase,
    dependency_phase: Option<nix_worker_protocol::BuildPathsFailurePhase>,
    dependency_result: Option<nix_worker_protocol::BuildPathsFailureResult>,
}

impl fmt::Display for StoredLoadFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("stored build request loading failed")
    }
}

impl std::error::Error for StoredLoadFailure {}

pub fn stored_load_failure_phase(error: &io::Error) -> Option<StoredLoadFailurePhase> {
    error
        .get_ref()
        .and_then(|error| error.downcast_ref::<StoredLoadFailure>())
        .map(|failure| failure.phase)
}

pub fn stored_load_dependency_phase(
    error: &io::Error,
) -> Option<nix_worker_protocol::BuildPathsFailurePhase> {
    error
        .get_ref()
        .and_then(|error| error.downcast_ref::<StoredLoadFailure>())
        .and_then(|failure| failure.dependency_phase)
}

pub fn stored_load_dependency_result(
    error: &io::Error,
) -> Option<nix_worker_protocol::BuildPathsFailureResult> {
    error
        .get_ref()
        .and_then(|error| error.downcast_ref::<StoredLoadFailure>())
        .and_then(|failure| failure.dependency_result.clone())
}

fn stored_load_error(phase: StoredLoadFailurePhase) -> io::Error {
    io::Error::other(StoredLoadFailure {
        phase,
        dependency_phase: None,
        dependency_result: None,
    })
}

type StoredInputs = Vec<(Vec<u8>, Vec<Vec<u8>>)>;

pub(crate) fn stored_output_paths(
    path: &std::path::Path,
    backend: &mut (impl crate::store::export::StoreExportBackend + ?Sized),
) -> io::Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let contents = load_derivation(path, backend, &mut (16 * 1024 * 1024))?;
    let stored = derivation::parse(&contents)?;
    let mut outputs = Vec::with_capacity(stored.outputs.len());
    for (name, path, _, _) in stored.outputs {
        if name.is_empty() || path.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unsupported derivation output",
            ));
        }
        outputs.push((name, path));
    }
    outputs.sort();
    Ok(outputs)
}

fn load_derivation(
    path: &std::path::Path,
    backend: &mut (impl crate::store::export::StoreExportBackend + ?Sized),
    remaining_bytes: &mut u64,
) -> io::Result<Vec<u8>> {
    let started = std::time::Instant::now();
    let contents = crate::store::export::load_stored_derivation(path, 16 * 1024 * 1024, backend)?;
    tracing::debug!(event = "gateway.stored_graph.derivation_read", derivation_path = %path.display(), elapsed_us = started.elapsed().as_micros() as u64, bytes = contents.len(), remaining_bytes = *remaining_bytes);
    *remaining_bytes = remaining_bytes.checked_sub(contents.len() as u64).ok_or_else(|| {
        tracing::warn!(event = "gateway.stored_graph.rejected", phase = "derivation-byte-limit", derivation_path = %path.display(), remaining_bytes = *remaining_bytes, derivation_bytes = contents.len(), "stored derivation byte budget exceeded");
        stored_load_error(StoredLoadFailurePhase::DerivationByteLimit)
    })?;
    Ok(contents)
}

fn load_cached_derivation(
    path: &std::path::Path,
    backend: &mut (impl crate::store::export::StoreExportBackend + ?Sized),
    remaining_bytes: &mut u64,
    derivations: &mut std::collections::BTreeMap<std::path::PathBuf, Vec<u8>>,
) -> io::Result<Vec<u8>> {
    if let Some(contents) = derivations.get(path) {
        tracing::debug!(event = "gateway.stored_graph.derivation_cache_hit", derivation_path = %path.display(), bytes = contents.len(), cached_derivations = derivations.len());
        return Ok(contents.clone());
    }
    let contents = load_derivation(path, backend, remaining_bytes)?;
    derivations.insert(path.to_owned(), contents.clone());
    Ok(contents)
}

pub type StoredRealizations =
    std::collections::BTreeMap<Vec<u8>, Vec<nix_worker_protocol::BuildOutput>>;

type RealizeSelectedOutputs<'a> = dyn FnMut(&[Vec<u8>]) -> io::Result<BTreeSet<Vec<u8>>> + 'a;

// Only resolved missing edges belong here: valid selected outputs cut the graph.
#[derive(Default)]
struct MissingDependencies {
    paths: std::collections::BTreeMap<std::path::PathBuf, usize>,
    edges: Vec<BTreeSet<usize>>,
    components: Vec<usize>,
    sizes: Vec<usize>,
    dirty: bool,
    #[cfg(test)]
    validation_visits: usize,
    #[cfg(test)]
    validation_edges: usize,
    #[cfg(test)]
    validation_passes: usize,
}

impl MissingDependencies {
    fn node(&mut self, path: &std::path::Path) -> usize {
        if let Some(index) = self.paths.get(path) {
            return *index;
        }
        let index = self.edges.len();
        self.paths.insert(path.to_path_buf(), index);
        self.edges.push(BTreeSet::new());
        self.components.push(index);
        self.sizes.push(1);
        index
    }

    fn component(&mut self, mut node: usize) -> usize {
        while self.components[node] != node {
            self.components[node] = self.components[self.components[node]];
            node = self.components[node];
        }
        node
    }

    fn insert(&mut self, parent: &std::path::Path, child: &std::path::Path) {
        let parent = self.node(parent);
        let child = self.node(child);
        if self.edges[parent].contains(&child) {
            return;
        }
        let mut parent_component = self.component(parent);
        let mut child_component = self.component(child);
        // Joining distinct weak components cannot close a directed cycle. Defer
        // potentially cyclic edges to one shared pass over the resolved frontier.
        if parent_component == child_component {
            self.dirty = true;
        } else {
            if self.sizes[parent_component] < self.sizes[child_component] {
                std::mem::swap(&mut parent_component, &mut child_component);
            }
            self.components[child_component] = parent_component;
            self.sizes[parent_component] += self.sizes[child_component];
        }
        self.edges[parent].insert(child);
    }

    fn validate_frontier(&mut self) -> Result<(), std::path::PathBuf> {
        if !self.dirty {
            return Ok(());
        }
        #[cfg(test)]
        {
            self.validation_passes += 1;
        }
        let mut colors = vec![0u8; self.edges.len()];
        for root in 0..self.edges.len() {
            if colors[root] != 0 {
                continue;
            }
            colors[root] = 1;
            #[cfg(test)]
            {
                self.validation_visits += 1;
            }
            let mut stack = vec![(root, self.edges[root].iter())];
            while let Some((node, children)) = stack.last_mut() {
                if let Some(&child) = children.next() {
                    #[cfg(test)]
                    {
                        self.validation_edges += 1;
                    }
                    if colors[child] == 1 {
                        return Err(self
                            .paths
                            .iter()
                            .find(|(_, index)| **index == child)
                            .expect("cycle node has a path")
                            .0
                            .clone());
                    }
                    if colors[child] == 0 {
                        colors[child] = 1;
                        #[cfg(test)]
                        {
                            self.validation_visits += 1;
                        }
                        stack.push((child, self.edges[child].iter()));
                    }
                } else {
                    colors[*node] = 2;
                    stack.pop();
                }
            }
        }
        self.dirty = false;
        Ok(())
    }
}

#[cfg(test)]
mod missing_dependencies_tests {
    use super::MissingDependencies;
    use std::path::PathBuf;

    #[test]
    fn shared_subgraph_validation_work_is_linear_per_frontier() {
        for tree_nodes in [255, 24_999] {
            let mut graph = MissingDependencies::default();
            let fans = tree_nodes;
            let path = |index| PathBuf::from(format!("node-{index}"));
            for node in 1..=tree_nodes + fans {
                graph.insert(&path(0), &path(node));
            }
            graph.validate_frontier().unwrap();
            assert_eq!(graph.validation_visits, 0, "tree edges need no scan");
            // Children before parents leaves a complete shared tree for every fan-in.
            for node in (1..=tree_nodes).rev() {
                for child in [node * 2, node * 2 + 1] {
                    if child <= tree_nodes {
                        graph.insert(&path(node), &path(child));
                    }
                }
            }
            for fan in tree_nodes + 1..=tree_nodes + fans {
                graph.insert(&path(fan), &path(1));
            }
            graph.validate_frontier().unwrap();
            assert_eq!(graph.validation_passes, 1);
            assert_eq!(
                graph.validation_edges,
                tree_nodes + fans + tree_nodes - 1 + fans
            );
            eprintln!(
                "shared_frontier nodes={} node_visits={} edge_visits={} passes={}",
                tree_nodes + fans + 1,
                graph.validation_visits,
                graph.validation_edges,
                graph.validation_passes
            );
            assert!(
                graph.validation_visits <= tree_nodes + fans + 1,
                "shared frontier repeated node visits: {} for {} nodes",
                graph.validation_visits,
                tree_nodes + fans + 1
            );
            // No new resolved edges: no redundant second pass.
            graph.validate_frontier().unwrap();
            assert_eq!(graph.validation_passes, 1);
        }
    }
    #[test]
    fn chain_frontiers_skip_validation_and_later_cycle_is_detected() {
        let mut graph = MissingDependencies::default();
        let path = |index| PathBuf::from(format!("node-{index}"));
        for node in 0..5000 {
            graph.insert(&path(node), &path(node + 1));
            graph.validate_frontier().unwrap();
        }
        assert_eq!(graph.validation_passes, 0);
        assert_eq!(graph.validation_visits, 0);
        graph.insert(&path(5000), &path(0));
        assert_eq!(graph.validate_frontier(), Err(path(0)));
        assert_eq!(graph.validation_passes, 1);
        assert_eq!(graph.validation_visits, 5001);
    }
}

struct StoredBuilds<'a, B: ?Sized> {
    backend: &'a mut B,
    roots: &'a mut dyn crate::store::export::TemporaryRoots,
    backends: &'a [BackendTarget],
    remaining_bytes: u64,
    limits: StoredBuildLimits,
    peak_depth: usize,
    dependency_decisions: [usize; 2],
    pending_outputs: BTreeSet<Vec<u8>>,
    valid_outputs: BTreeSet<Vec<u8>>,
    checked_outputs: BTreeSet<Vec<u8>>,
    pruned: BTreeSet<Vec<u8>>,
    derivations: std::collections::BTreeMap<std::path::PathBuf, Vec<u8>>,
    visiting: BTreeSet<Vec<u8>>,
    completed: BTreeSet<Vec<u8>>,
    builds: Vec<BuildRequest>,
    failure_context: Option<(std::path::PathBuf, usize, usize)>,
    prepared: std::collections::BTreeMap<std::path::PathBuf, (BuildRequest, StoredInputs)>,
    provisional_output: &'a mut dyn FnMut(&[u8]) -> io::Result<bool>,
    output_substitution: crate::service::config::OutputSubstitution,
    realize_outputs: &'a mut RealizeSelectedOutputs<'a>,
}

impl<B: crate::store::export::StoreExportBackend + ?Sized> StoredBuilds<'_, B> {
    fn load(&mut self, paths: &[std::path::PathBuf]) -> io::Result<Vec<BuildRequest>> {
        let started = std::time::Instant::now();
        let span = tracing::debug_span!("gateway.stored_graph.load", target_count = paths.len());
        let _entered = span.enter();
        self.prepare_frontiers(paths)
            .inspect_err(|error| self.report_failure(error))?;
        for path in paths {
            self.visit(path)
                .inspect_err(|error| self.report_failure(error))?;
            let peak_memory_estimate_bytes = self.memory_estimate();
            tracing::info!(event = "gateway.stored_graph.admitted", derivation_path = %path.display(), nodes = self.completed.len(), derivations_visited = self.completed.len(), derivations_pruned = self.pruned.len(), load_time_ms = started.elapsed().as_millis() as u64, peak_memory_estimate_bytes, depth = self.peak_depth, derivation_bytes = self.limits.maximum_bytes - self.remaining_bytes, node_limit = self.limits.maximum_nodes, depth_limit = self.limits.maximum_depth, byte_limit = self.limits.maximum_bytes, "stored dependency graph admitted");
        }
        tracing::debug!(
            event = "gateway.stored_graph.dependencies",
            elapsed_ms = started.elapsed().as_millis() as u64,
            nodes = self.completed.len(),
            cached_derivations = self.derivations.len(),
            depth = self.peak_depth,
            derivation_bytes = self.limits.maximum_bytes - self.remaining_bytes,
            selected_outputs_pending_count = self.dependency_decisions[0],
            selected_outputs_present_count = self.dependency_decisions[1],
            reason = "selected-output-validity-or-provisional-status"
        );
        opentelemetry::global::meter("telchar")
            .f64_histogram("telchar.stored_graph.load.duration")
            .with_unit("s")
            .build()
            .record(started.elapsed().as_secs_f64(), &[]);
        Ok(std::mem::take(&mut self.builds))
    }

    fn report_failure(&self, error: &io::Error) {
        let (path, nodes, depth) = self
            .failure_context
            .as_ref()
            .expect("graph operation context");
        tracing::warn!(event = "gateway.stored_graph.failed", phase = stored_load_failure_phase(error).map(StoredLoadFailurePhase::as_str).unwrap_or("unknown"), derivation_path = %path.display(), nodes, depth, derivation_bytes = self.limits.maximum_bytes - self.remaining_bytes, node_limit = self.limits.maximum_nodes, depth_limit = self.limits.maximum_depth, byte_limit = self.limits.maximum_bytes, "stored dependency graph admission failed");
    }

    fn memory_estimate(&self) -> u64 {
        let contents = self.limits.maximum_bytes - self.remaining_bytes;
        // Text copies and parsed requests coexist; collection bookkeeping is estimated per entry.
        contents
            .saturating_mul(4)
            .saturating_add((self.derivations.len() as u64).saturating_mul(1024))
            .saturating_add((self.checked_outputs.len() as u64).saturating_mul(512))
            .saturating_add((self.limits.read_workers as u64).saturating_mul(16 * 1024 * 1024))
    }

    fn output_hashes(
        &mut self,
        path: &std::path::Path,
        mask: bool,
        visiting: &mut BTreeSet<std::path::PathBuf>,
        known: &mut BTreeSet<std::path::PathBuf>,
        hashes: &mut std::collections::BTreeMap<
            (std::path::PathBuf, bool),
            std::collections::BTreeMap<Vec<u8>, String>,
        >,
    ) -> io::Result<std::collections::BTreeMap<Vec<u8>, String>> {
        enum Step {
            Enter(std::path::PathBuf, bool),
            Complete(
                std::path::PathBuf,
                bool,
                derivation::StoredDerivation,
                std::time::Instant,
            ),
        }
        let mut stack = vec![Step::Enter(path.to_path_buf(), mask)];
        while let Some(step) = stack.pop() {
            match step {
                Step::Enter(path, mask) => {
                    let key = (path.clone(), mask);
                    if hashes.contains_key(&key) {
                        tracing::debug!(event = "gateway.stored_graph.hash_cache_hit", derivation_path = %path.display(), mask_outputs = mask);
                        continue;
                    }
                    let started = std::time::Instant::now();
                    if visiting.contains(&path) {
                        return Err(stored_load_error(StoredLoadFailurePhase::DependencyCycle));
                    }
                    if visiting.len() >= self.limits.maximum_depth {
                        return Err(stored_load_error(
                            StoredLoadFailurePhase::DependencyDepthLimit,
                        ));
                    }
                    visiting.insert(path.to_path_buf());
                    known.insert(path.to_path_buf());
                    if known.len() > self.limits.maximum_nodes {
                        return Err(stored_load_error(
                            StoredLoadFailurePhase::DependencyNodeLimit,
                        ));
                    }
                    self.roots.retain(path.as_os_str().as_encoded_bytes())?;
                    let contents = load_cached_derivation(
                        &path,
                        self.backend,
                        &mut self.remaining_bytes,
                        &mut self.derivations,
                    )?;
                    let stored = derivation::parse(&contents)?;
                    let fixed = stored
                        .outputs
                        .iter()
                        .all(|(_, _, algorithm, _)| !algorithm.is_empty());
                    let children = if fixed {
                        Vec::new()
                    } else {
                        stored
                            .input_derivations
                            .iter()
                            .map(|(input, _)| {
                                Ok(std::path::PathBuf::from(
                                    std::str::from_utf8(input).map_err(io::Error::other)?,
                                ))
                            })
                            .collect::<io::Result<Vec<_>>>()?
                    };
                    stack.push(Step::Complete(path, mask, stored, started));
                    stack.extend(
                        children
                            .into_iter()
                            .rev()
                            .map(|child| Step::Enter(child, false)),
                    );
                }
                Step::Complete(path, mask, stored, started) => {
                    let key = (path.clone(), mask);
                    let result = if stored
                        .outputs
                        .iter()
                        .all(|(_, _, algorithm, _)| !algorithm.is_empty())
                    {
                        outputs::stored_fixed_hashes(&stored)?
                    } else {
                        let mut inputs =
                            std::collections::BTreeMap::<String, BTreeSet<Vec<u8>>>::new();
                        for (input, names) in &stored.input_derivations {
                            let input_path = std::path::Path::new(
                                std::str::from_utf8(input).map_err(io::Error::other)?,
                            );
                            let child = hashes
                                .get(&(input_path.to_path_buf(), false))
                                .ok_or_else(unsupported_request)?;
                            let contents = self.derivations.get(input_path).unwrap();
                            let fixed = derivation::parse(contents)?
                                .outputs
                                .iter()
                                .all(|(_, _, algorithm, _)| !algorithm.is_empty());
                            for name in names {
                                let hash = child.get(name).ok_or_else(|| {
                                    stored_load_error(StoredLoadFailurePhase::SelectedOutput)
                                })?;
                                inputs.entry(hash.clone()).or_default().insert(if fixed {
                                    b"out".to_vec()
                                } else {
                                    name.clone()
                                });
                            }
                        }
                        let hash = outputs::hash_hex(&outputs::stored_hash(&stored, &inputs, mask));
                        stored
                            .outputs
                            .iter()
                            .map(|(name, _, _, _)| (name.clone(), hash.clone()))
                            .collect()
                    };
                    visiting.remove(&path);
                    tracing::debug!(event = "gateway.stored_graph.hash_completed", derivation_path = %path.display(), mask_outputs = mask, elapsed_us = started.elapsed().as_micros() as u64, known_derivations = known.len(), cached_hashes = hashes.len(), dependency_count = stored.input_derivations.len());
                    hashes.insert(key, result);
                }
            }
        }
        hashes
            .get(&(path.to_path_buf(), mask))
            .cloned()
            .ok_or_else(unsupported_request)
    }

    fn prepare_frontiers(&mut self, paths: &[std::path::PathBuf]) -> io::Result<()> {
        if self.output_substitution == crate::service::config::OutputSubstitution::ForceOff {
            return Ok(());
        }
        let mut missing = MissingDependencies::default();
        let mut frontier = paths.to_vec();
        let mut depth = 0;
        while !frontier.is_empty() {
            self.failure_context =
                Some((frontier[0].clone(), self.prepared.len(), self.peak_depth));
            if depth >= self.limits.maximum_depth {
                return Err(stored_load_error(
                    StoredLoadFailurePhase::DependencyDepthLimit,
                ));
            }
            depth += 1;
            let mut inputs = Vec::new();
            let mut parents = Vec::new();
            for path in frontier {
                if self.prepared.contains_key(&path) {
                    continue;
                }
                self.failure_context = Some((path.clone(), self.prepared.len(), self.peak_depth));
                if self.prepared.len() >= self.limits.maximum_nodes {
                    return Err(stored_load_error(
                        StoredLoadFailurePhase::DependencyNodeLimit,
                    ));
                }
                self.peak_depth = self.peak_depth.max(depth);
                self.failure_context = Some((path.clone(), self.prepared.len(), self.peak_depth));
                self.roots.retain(path.as_os_str().as_encoded_bytes())?;
                let (request, dependencies) = BuildRequest::load_stored_with_inputs(
                    &path,
                    self.backend,
                    self.backends,
                    &mut self.remaining_bytes,
                    &mut self.derivations,
                    self.limits.read_workers,
                    &mut self
                        .failure_context
                        .as_mut()
                        .expect("graph operation context")
                        .0,
                )?;
                parents.extend(std::iter::repeat_n(path.clone(), dependencies.len()));
                inputs.extend(dependencies.iter().cloned());
                self.prepared.insert(path, (request, dependencies));
            }
            self.check_frontier(&inputs)?;
            frontier = Vec::new();
            let mut seen = BTreeSet::new();
            for (parent, (path, names)) in parents.into_iter().zip(inputs) {
                let input_path = std::path::PathBuf::from(
                    std::str::from_utf8(&path)
                        .map_err(|_| stored_load_error(StoredLoadFailurePhase::DependencyPath))?,
                );
                self.failure_context =
                    Some((input_path.clone(), self.prepared.len(), self.peak_depth));
                if self.dependency_missing(&input_path, names)? {
                    missing.insert(&parent, &input_path);
                    if !self.prepared.contains_key(&input_path) && seen.insert(input_path.clone()) {
                        frontier.push(input_path);
                    }
                }
            }
            if let Err(path) = missing.validate_frontier() {
                self.failure_context = Some((path, self.prepared.len(), self.peak_depth));
                return Err(stored_load_error(StoredLoadFailurePhase::DependencyCycle));
            }
        }
        Ok(())
    }

    fn visit(&mut self, path: &std::path::Path) -> io::Result<()> {
        enum Step {
            Enter(std::path::PathBuf),
            Dependency(Vec<u8>, Vec<Vec<u8>>),
            Complete(BuildRequest, std::time::Instant),
        }
        let mut stack = vec![Step::Enter(path.to_path_buf())];
        while let Some(step) = stack.pop() {
            match step {
                Step::Complete(request, started) => {
                    self.visiting.remove(request.derivation_path());
                    self.completed.insert(request.derivation_path().to_vec());
                    tracing::debug!(event = "gateway.stored_graph.visit_completed", derivation_path = %String::from_utf8_lossy(request.derivation_path()), elapsed_us = started.elapsed().as_micros() as u64, completed = self.completed.len(), active_depth = self.visiting.len(), input_count = request.input_sources.len());
                    self.builds.push(request);
                }
                Step::Dependency(input_path, output_names) => {
                    let input_path =
                        std::path::Path::new(std::str::from_utf8(&input_path).map_err(|_| {
                            stored_load_error(StoredLoadFailurePhase::DependencyPath)
                        })?);
                    self.failure_context = Some((
                        input_path.to_path_buf(),
                        self.completed.len() + self.visiting.len(),
                        self.peak_depth,
                    ));
                    if self.dependency_missing(input_path, output_names)? {
                        stack.push(Step::Enter(input_path.to_path_buf()));
                    }
                }
                Step::Enter(path) => {
                    if let Some((request, inputs, started)) = self.enter(&path)? {
                        stack.push(Step::Complete(request, started));
                        stack.extend(
                            inputs
                                .into_iter()
                                .rev()
                                .map(|(path, names)| Step::Dependency(path, names)),
                        );
                    }
                }
            }
        }
        Ok(())
    }

    fn enter(
        &mut self,
        path: &std::path::Path,
    ) -> io::Result<Option<(BuildRequest, StoredInputs, std::time::Instant)>> {
        let key = path.as_os_str().as_encoded_bytes().to_vec();
        if self.completed.contains(&key) {
            tracing::debug!(event = "gateway.stored_graph.visit_deduplicated", derivation_path = %path.display());
            return Ok(None);
        }
        let started = std::time::Instant::now();
        let nodes = self.completed.len() + self.visiting.len();
        let depth = self.visiting.len();
        self.failure_context = Some((path.to_path_buf(), nodes, self.peak_depth));
        let failure = if self.visiting.contains(&key) {
            Some(StoredLoadFailurePhase::DependencyCycle)
        } else if depth >= self.limits.maximum_depth {
            Some(StoredLoadFailurePhase::DependencyDepthLimit)
        } else if nodes >= self.limits.maximum_nodes {
            Some(StoredLoadFailurePhase::DependencyNodeLimit)
        } else {
            None
        };
        if let Some(phase) = failure {
            tracing::warn!(event = "gateway.stored_graph.rejected", phase = phase.as_str(), derivation_path = %path.display(), nodes, depth, node_limit = self.limits.maximum_nodes, depth_limit = self.limits.maximum_depth, byte_limit = self.limits.maximum_bytes, "stored dependency graph rejected");
            return Err(stored_load_error(phase));
        }
        self.visiting.insert(key.clone());
        self.peak_depth = self.peak_depth.max(self.visiting.len());
        self.failure_context = Some((path.to_path_buf(), nodes + 1, self.peak_depth));
        self.roots.retain(&key)?;
        let (request, inputs) = match self.prepared.remove(path) {
            Some(prepared) => prepared,
            None => {
                let loaded = BuildRequest::load_stored_with_inputs(
                    path,
                    self.backend,
                    self.backends,
                    &mut self.remaining_bytes,
                    &mut self.derivations,
                    self.limits.read_workers,
                    &mut self
                        .failure_context
                        .as_mut()
                        .expect("graph operation context")
                        .0,
                )?;
                self.check_frontier(&loaded.1)?;
                loaded
            }
        };
        Ok(Some((request, inputs, started)))
    }

    fn check_frontier(&mut self, inputs: &StoredInputs) -> io::Result<()> {
        let started = std::time::Instant::now();
        let mut outputs = std::collections::BTreeMap::new();
        for (path, names) in inputs {
            let path = std::path::Path::new(
                std::str::from_utf8(path)
                    .map_err(|_| stored_load_error(StoredLoadFailurePhase::DependencyPath))?,
            );
            if let Some((context_path, _, _)) = &mut self.failure_context {
                *context_path = path.to_path_buf();
            }
            let contents = self.derivations.get(path).ok_or_else(unsupported_request)?;
            let stored = derivation::parse(contents)?;
            for name in names {
                let (_, output, _, _) = stored
                    .outputs
                    .iter()
                    .find(|(candidate, _, _, _)| candidate == name)
                    .ok_or_else(|| stored_load_error(StoredLoadFailurePhase::SelectedOutput))?;
                if !self.checked_outputs.contains(output) {
                    outputs.insert(output.clone(), path.to_path_buf());
                }
            }
        }
        let paths = outputs.keys().cloned().collect::<Vec<_>>();
        for batch in paths.chunks(1024) {
            if let Some((path, _, _)) = &mut self.failure_context {
                *path = "unknown-output-batch".into();
            }
            let querying = std::time::Instant::now();
            let valid = self.backend.query_valid_paths(batch)?;
            for output in batch {
                if let Some((path, _, _)) = &mut self.failure_context {
                    *path = outputs.get(output).ok_or_else(unsupported_request)?.clone();
                }
                if valid.contains(output) {
                    self.roots.retain(output)?;
                    self.valid_outputs.insert(output.clone());
                }
                self.checked_outputs.insert(output.clone());
            }
            tracing::debug!(
                event = "gateway.stored_graph.validity_batch",
                paths = batch.len(),
                valid = valid.len(),
                elapsed_us = querying.elapsed().as_micros() as u64
            );
        }
        self.realize_frontier(inputs)?;
        tracing::debug!(
            event = "gateway.stored_graph.frontier_checked",
            dependencies = inputs.len(),
            unique_queries = outputs.len(),
            elapsed_us = started.elapsed().as_micros() as u64,
            pending = self.pending_outputs.len(),
            valid = self.valid_outputs.len()
        );
        Ok(())
    }

    fn realize_frontier(&mut self, inputs: &StoredInputs) -> io::Result<()> {
        let mut selected = std::collections::BTreeMap::new();
        for (path, names) in inputs {
            let input_path = std::path::Path::new(
                std::str::from_utf8(path)
                    .map_err(|_| stored_load_error(StoredLoadFailurePhase::DependencyPath))?,
            );
            if let Some((context_path, _, _)) = &mut self.failure_context {
                *context_path = input_path.to_path_buf();
            }
            let contents = self
                .derivations
                .get(input_path)
                .ok_or_else(unsupported_request)?;
            let input = derivation::parse(contents)?;
            for name in names {
                let (_, output, _, _) = input
                    .outputs
                    .iter()
                    .find(|(candidate, _, _, _)| candidate == name)
                    .ok_or_else(|| stored_load_error(StoredLoadFailurePhase::SelectedOutput))?;
                if self.valid_outputs.contains(output)
                    || self.pending_outputs.contains(output)
                    || selected.contains_key(output)
                {
                    continue;
                }
                if (self.provisional_output)(output)? {
                    self.pending_outputs.insert(output.clone());
                    continue;
                }
                let producer = BuildRequest::from_stored_derivation(path, contents, self.backends)?;
                if !self.output_substitution.allows_fetch(&producer)? {
                    self.pending_outputs.insert(output.clone());
                    continue;
                }
                let authority = producer
                    .output_authorities()
                    .iter()
                    .find(|authority| authority.name() == name)
                    .ok_or_else(unsupported_request)?;
                // Retain on the graph connection before the substitution connection can close.
                self.roots.retain(output)?;
                selected.insert(
                    output.clone(),
                    (
                        authority.expected_content_address(),
                        input_path.to_path_buf(),
                    ),
                );
            }
        }
        let paths = selected.keys().cloned().collect::<Vec<_>>();
        for batch in paths.chunks(self.limits.read_workers) {
            if let Some((path, _, _)) = &mut self.failure_context {
                // A batch-level failure cannot identify an individual producer.
                *path = "unknown-output-batch".into();
            }
            let realized = (self.realize_outputs)(batch)?;
            if !realized.is_subset(&batch.iter().cloned().collect()) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "substituted output set was not requested",
                ));
            }
            // A substitution reply is not authority to prune. Check fresh registration,
            // provisional state, and the selected output's content address independently.
            let valid = self
                .backend
                .query_valid_paths(&realized.iter().cloned().collect::<Vec<_>>())?;
            for output in batch {
                let (content_address, producer_path) =
                    selected.get(output).ok_or_else(unsupported_request)?;
                if let Some((path, _, _)) = &mut self.failure_context {
                    *path = producer_path.clone();
                }
                if realized.contains(output)
                    && valid.contains(output)
                    && !(self.provisional_output)(output)?
                {
                    crate::store::export::validate_store_output_content(
                        std::path::Path::new(
                            std::str::from_utf8(output).map_err(io::Error::other)?,
                        ),
                        content_address.as_deref(),
                        self.backend,
                    )?;
                    self.valid_outputs.insert(output.clone());
                } else {
                    self.pending_outputs.insert(output.clone());
                }
            }
        }
        Ok(())
    }

    fn dependency_missing(
        &mut self,
        input_path: &std::path::Path,
        output_names: Vec<Vec<u8>>,
    ) -> io::Result<bool> {
        let contents = load_cached_derivation(
            input_path,
            self.backend,
            &mut self.remaining_bytes,
            &mut self.derivations,
        )?;
        let input = derivation::parse(&contents).map_err(|error| {
                tracing::warn!(event = "gateway.stored_dependency.rejected", derivation_path = %input_path.display(), diagnostic = %error, "stored dependency parsing failed");
                stored_load_error(StoredLoadFailurePhase::DependencyParse)
            })?;
        let mut missing = false;
        for name in output_names {
            let (_, output, _, _) = input
                .outputs
                .iter()
                .find(|(candidate, _, _, _)| candidate == &name)
                .ok_or_else(|| stored_load_error(StoredLoadFailurePhase::SelectedOutput))?;
            // Pending dependencies remain in this request's graph; execution revalidates outputs.
            if self.pending_outputs.contains(output) {
                tracing::debug!(event = "gateway.stored_graph.pending_output_deduplicated");
                missing = true;
                continue;
            }
            let provisional_started = std::time::Instant::now();
            let provisional = (self.provisional_output)(output)?;
            tracing::debug!(
                event = "gateway.stored_graph.provisional_checked",
                elapsed_us = provisional_started.elapsed().as_micros() as u64,
                provisional
            );
            if provisional {
                self.pending_outputs.insert(output.clone());
                missing = true;
                continue;
            }
            if !self.valid_outputs.contains(output) {
                self.pending_outputs.insert(output.clone());
                missing = true;
            }
        }
        self.dependency_decisions[usize::from(!missing)] += 1;
        if !missing {
            self.pruned
                .insert(input_path.as_os_str().as_encoded_bytes().to_vec());
        }
        Ok(missing)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct OutputAuthority {
    name: Vec<u8>,
    path: Vec<u8>,
    hash_algorithm: Vec<u8>,
    hash: Vec<u8>,
}

impl OutputAuthority {
    pub fn name(&self) -> &[u8] {
        &self.name
    }

    pub fn path(&self) -> &[u8] {
        &self.path
    }

    pub fn hash_algorithm(&self) -> &[u8] {
        &self.hash_algorithm
    }

    pub fn hash(&self) -> &[u8] {
        &self.hash
    }

    pub fn expected_content_address(&self) -> Option<String> {
        if self.hash_algorithm.is_empty() {
            return None;
        }
        let method = if self.hash_algorithm.starts_with(b"r:") {
            "fixed:r:"
        } else {
            "fixed:"
        };
        let algorithm = self
            .hash_algorithm
            .strip_prefix(b"r:")
            .unwrap_or(&self.hash_algorithm);
        let hash = decode_hex(&self.hash)?;
        Some(format!(
            "{method}{}:{}",
            std::str::from_utf8(algorithm).ok()?,
            encode_nix_base32(&hash)
        ))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TrivialBuildReason {
    PreferLocalBuild,
    Builtin,
}

impl TrivialBuildReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PreferLocalBuild => "preferLocalBuild",
            Self::Builtin => "builtin",
        }
    }
}

pub type OriginalDerivations = std::collections::BTreeMap<Vec<u8>, Vec<u8>>;

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct BuildRequest {
    derivation_path: Vec<u8>,
    expected_outputs: Vec<(Vec<u8>, Vec<u8>)>,
    output_authorities: Vec<OutputAuthority>,
    input_sources: Vec<Vec<u8>>,
    system: String,
    required_system_features: Vec<String>,
    builder: Vec<u8>,
    arguments: Vec<Vec<u8>>,
    environment: Vec<(Vec<u8>, Vec<u8>)>,
}

impl BuildRequest {
    pub fn load_stored(
        derivation_path: &std::path::Path,
        backend: &mut (impl crate::store::export::StoreExportBackend + ?Sized),
        backends: &[BackendTarget],
    ) -> io::Result<Self> {
        Self::load_stored_with_inputs(
            derivation_path,
            backend,
            backends,
            &mut (64 * 1024 * 1024),
            &mut Default::default(),
            StoredBuildLimits::default().read_workers,
            &mut derivation_path.to_path_buf(),
        )
        .map(|(request, _)| request)
    }

    pub fn load_stored_builds(
        derivation_path: &std::path::Path,
        backend: &mut (impl crate::store::export::StoreExportBackend + ?Sized),
        roots: &mut dyn crate::store::export::TemporaryRoots,
        backends: &[BackendTarget],
        limits: StoredBuildLimits,
    ) -> io::Result<Vec<Self>> {
        Self::load_stored_builds_many(
            &[derivation_path.to_path_buf()],
            backend,
            roots,
            backends,
            limits,
        )
    }

    pub fn load_stored_builds_many(
        derivation_paths: &[std::path::PathBuf],
        backend: &mut (impl crate::store::export::StoreExportBackend + ?Sized),
        roots: &mut dyn crate::store::export::TemporaryRoots,
        backends: &[BackendTarget],
        limits: StoredBuildLimits,
    ) -> io::Result<Vec<Self>> {
        StoredBuilds {
            backend,
            roots,
            backends,
            remaining_bytes: limits.maximum_bytes,
            limits,
            peak_depth: 0,
            derivations: Default::default(),
            visiting: BTreeSet::new(),
            completed: BTreeSet::new(),
            builds: Vec::new(),
            prepared: Default::default(),
            failure_context: None,
            dependency_decisions: [0; 2],
            pending_outputs: BTreeSet::new(),
            valid_outputs: BTreeSet::new(),
            checked_outputs: BTreeSet::new(),
            pruned: BTreeSet::new(),
            provisional_output: &mut |_| Ok(false),
            output_substitution: crate::service::config::OutputSubstitution::ForceOff,
            realize_outputs: &mut |_| Ok(BTreeSet::new()),
        }
        .load(derivation_paths)
    }

    pub fn load_stored_builds_with_realizations(
        derivation_paths: &[std::path::PathBuf],
        backend: &mut (impl crate::store::export::StoreExportBackend + ?Sized),
        roots: &mut dyn crate::store::export::TemporaryRoots,
        backends: &[BackendTarget],
        limits: StoredBuildLimits,
        provisional_output: &mut dyn FnMut(&[u8]) -> io::Result<bool>,
    ) -> io::Result<(Vec<Self>, StoredRealizations)> {
        Self::load_stored_builds_with_originals(
            derivation_paths,
            backend,
            roots,
            backends,
            limits,
            provisional_output,
            false,
        )
        .map(|(builds, realizations, _)| (builds, realizations))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn load_stored_builds_with_originals(
        derivation_paths: &[std::path::PathBuf],
        backend: &mut (impl crate::store::export::StoreExportBackend + ?Sized),
        roots: &mut dyn crate::store::export::TemporaryRoots,
        backends: &[BackendTarget],
        limits: StoredBuildLimits,
        provisional_output: &mut dyn FnMut(&[u8]) -> io::Result<bool>,
        capture_originals: bool,
    ) -> io::Result<(Vec<Self>, StoredRealizations, OriginalDerivations)> {
        Self::load_stored_builds_with_output_realization(
            derivation_paths,
            backend,
            roots,
            backends,
            limits,
            provisional_output,
            capture_originals,
            crate::service::config::OutputSubstitution::ForceOff,
            &mut |_| Ok(BTreeSet::new()),
        )
    }

    /// Realizes selected dependency outputs before expanding their execution prerequisites.
    /// A successful realization still requires fresh validity and content validation.
    #[allow(clippy::too_many_arguments)]
    pub fn load_stored_builds_with_output_realization(
        derivation_paths: &[std::path::PathBuf],
        backend: &mut (impl crate::store::export::StoreExportBackend + ?Sized),
        roots: &mut dyn crate::store::export::TemporaryRoots,
        backends: &[BackendTarget],
        limits: StoredBuildLimits,
        provisional_output: &mut dyn FnMut(&[u8]) -> io::Result<bool>,
        capture_originals: bool,
        output_substitution: crate::service::config::OutputSubstitution,
        realize_outputs: &mut RealizeSelectedOutputs<'_>,
    ) -> io::Result<(Vec<Self>, StoredRealizations, OriginalDerivations)> {
        let mut loader = StoredBuilds {
            backend,
            roots,
            backends,
            remaining_bytes: limits.maximum_bytes,
            limits,
            peak_depth: 0,
            derivations: Default::default(),
            visiting: BTreeSet::new(),
            completed: BTreeSet::new(),
            builds: Vec::new(),
            prepared: Default::default(),
            failure_context: None,
            dependency_decisions: [0; 2],
            pending_outputs: BTreeSet::new(),
            valid_outputs: BTreeSet::new(),
            checked_outputs: BTreeSet::new(),
            pruned: BTreeSet::new(),
            provisional_output,
            output_substitution,
            realize_outputs,
        };
        let builds = loader.load(derivation_paths)?;
        let mut realizations = std::collections::BTreeMap::new();
        let mut hashes = std::collections::BTreeMap::new();
        let mut known = BTreeSet::new();
        let hashing_started = std::time::Instant::now();
        tracing::debug!(
            event = "gateway.stored_graph.realizations_started",
            nodes = builds.len()
        );
        for build in &builds {
            let path = std::path::Path::new(
                std::str::from_utf8(build.derivation_path()).map_err(io::Error::other)?,
            );
            let output_hashes =
                loader.output_hashes(path, true, &mut BTreeSet::new(), &mut known, &mut hashes)?;
            let outputs = build
                .expected_outputs()
                .iter()
                .map(|(name, path)| {
                    nix_worker_protocol::BuildOutput::new(
                        format!(
                            "sha256:{}!{}",
                            output_hashes.get(name).ok_or_else(unsupported_request)?,
                            std::str::from_utf8(name).map_err(io::Error::other)?
                        ),
                        std::str::from_utf8(path)
                            .map_err(io::Error::other)?
                            .to_owned(),
                    )
                })
                .collect::<io::Result<Vec<_>>>()?;
            realizations.insert(build.derivation_path().to_vec(), outputs);
        }
        tracing::debug!(
            event = "gateway.stored_graph.realizations_completed",
            elapsed_ms = hashing_started.elapsed().as_millis() as u64,
            nodes = builds.len(),
            known_derivations = known.len(),
            cached_hashes = hashes.len()
        );
        let originals = if capture_originals {
            builds
                .iter()
                .filter_map(|build| {
                    let path =
                        std::path::Path::new(std::str::from_utf8(build.derivation_path()).ok()?);
                    loader
                        .derivations
                        .remove(path)
                        .map(|bytes| (build.derivation_path().to_vec(), bytes))
                })
                .collect()
        } else {
            Default::default()
        };
        Ok((builds, realizations, originals))
    }

    fn load_stored_with_inputs(
        derivation_path: &std::path::Path,
        backend: &mut (impl crate::store::export::StoreExportBackend + ?Sized),
        backends: &[BackendTarget],
        remaining_bytes: &mut u64,
        derivations: &mut std::collections::BTreeMap<std::path::PathBuf, Vec<u8>>,
        read_workers: usize,
        failure_path: &mut std::path::PathBuf,
    ) -> io::Result<(Self, StoredInputs)> {
        *failure_path = derivation_path.to_path_buf();
        let contents =
            load_cached_derivation(derivation_path, backend, remaining_bytes, derivations)
                .map_err(|error| match stored_load_failure_phase(&error) {
                    Some(_) => error,
                    None => stored_load_error(StoredLoadFailurePhase::RootExport),
                })?;
        let mut request = Self::from_stored_derivation(
            derivation_path.as_os_str().as_encoded_bytes(),
            &contents,
            backends,
        )
        .map_err(|error| {
            tracing::warn!(event = "gateway.stored_derivation.rejected", derivation_path = %derivation_path.display(), diagnostic = %error, "stored derivation admission failed");
            stored_load_error(StoredLoadFailurePhase::RootAdmission)
        })?;
        let stored = derivation::parse(&contents)
            .map_err(|_| stored_load_error(StoredLoadFailurePhase::RootParse))?;
        let input_derivations = stored
            .input_derivations
            .iter()
            .map(|(path, _)| path.as_slice())
            .collect::<BTreeSet<_>>();
        request
            .input_sources
            .retain(|path| !input_derivations.contains(path.as_slice()));
        let paths = stored
            .input_derivations
            .iter()
            .map(|(path, _)| {
                std::str::from_utf8(path)
                    .map(std::path::PathBuf::from)
                    .map_err(|_| stored_load_error(StoredLoadFailurePhase::DependencyPath))
            })
            .collect::<io::Result<Vec<_>>>()?;
        let mut seen = BTreeSet::new();
        let paths = paths
            .into_iter()
            .filter(|path| !derivations.contains_key(path) && seen.insert(path.clone()))
            .collect::<Vec<_>>();
        let mut batches = paths.chunks(read_workers);
        let mut pending = std::collections::BTreeMap::new();
        for (input_derivation, output_names) in &stored.input_derivations {
            let input_path = std::path::Path::new(
                std::str::from_utf8(input_derivation)
                    .map_err(|_| stored_load_error(StoredLoadFailurePhase::DependencyPath))?,
            );
            *failure_path = input_path.to_path_buf();
            if !derivations.contains_key(input_path) {
                if !pending.contains_key(input_path) {
                    let batch = batches.next().ok_or_else(unsupported_request)?;
                    let started = std::time::Instant::now();
                    let results = backend.read_derivations(batch)?;
                    if results.len() != batch.len() {
                        return Err(stored_load_error(StoredLoadFailurePhase::DependencyExport));
                    }
                    pending.extend(batch.iter().cloned().zip(results));
                    tracing::debug!(
                        event = "gateway.stored_graph.read_batch",
                        paths = batch.len(),
                        workers = read_workers,
                        elapsed_us = started.elapsed().as_micros() as u64,
                        remaining_bytes = *remaining_bytes
                    );
                }
                let contents = pending
                    .remove(input_path)
                    .ok_or_else(unsupported_request)?
                    .map_err(|_| stored_load_error(StoredLoadFailurePhase::DependencyExport))?;
                *remaining_bytes = remaining_bytes
                    .checked_sub(contents.len() as u64)
                    .ok_or_else(|| {
                        stored_load_error(StoredLoadFailurePhase::DerivationByteLimit)
                    })?;
                derivations.insert(input_path.to_owned(), contents);
            }
            let input_contents =
                load_cached_derivation(input_path, backend, remaining_bytes, derivations).map_err(
                    |error| match stored_load_failure_phase(&error) {
                        Some(_) => error,
                        None => stored_load_error(StoredLoadFailurePhase::DependencyExport),
                    },
                )?;
            let input = derivation::parse(&input_contents).map_err(|error| {
                tracing::warn!(event = "gateway.stored_dependency.rejected", derivation_path = %input_path.display(), diagnostic = %error, "stored dependency parsing failed");
                stored_load_error(StoredLoadFailurePhase::DependencyParse)
            })?;
            for output_name in output_names {
                let output_path = input
                    .outputs
                    .iter()
                    .find(|(name, _, _, _)| name == output_name)
                    .map(|(_, path, _, _)| path.clone())
                    .ok_or_else(|| stored_load_error(StoredLoadFailurePhase::SelectedOutput))?;
                request.input_sources.push(output_path);
            }
        }
        *failure_path = derivation_path.to_path_buf();
        request.input_sources.sort();
        request.input_sources.dedup();
        request
            .validate_for_execution()
            .map_err(|_| stored_load_error(StoredLoadFailurePhase::FinalValidation))?;
        tracing::debug!(event = "worker.build.admission", source = "stored-resolved", derivation_path = %derivation_path.display(), input_count = request.input_sources.len(), dependency_count = stored.input_derivations.len(), output_count = request.expected_outputs.len());
        Ok((request, stored.input_derivations))
    }

    pub fn from_stored_derivation(
        derivation_path: &[u8],
        contents: &[u8],
        backends: &[BackendTarget],
    ) -> io::Result<Self> {
        let stored = derivation::parse(contents).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("stored derivation parse failed: {error}"),
            )
        })?;
        let required_system_features = required_system_features(&stored.environment)?;
        let required_features = required_system_features
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>();
        let system = std::str::from_utf8(&stored.system).map_err(|_| unsupported_request())?;
        validate_builtin_builder(system, &stored.builder)?;
        if system.is_empty()
            || !backends
                .iter()
                .any(|backend| backend.supports(system, &required_features))
            || environment_value(&stored.environment, b"system")
                .is_some_and(|value| value != stored.system.as_slice())
            || environment_value(&stored.environment, b"builder")
                .is_some_and(|value| value != stored.builder.as_slice())
            || environment_value(&stored.environment, b"name")
                .is_some_and(|value| Some(value) != derivation_name(derivation_path))
        {
            return Err(unsupported_request());
        }
        let mut expected_outputs = Vec::with_capacity(stored.outputs.len());
        let mut output_authorities = Vec::with_capacity(stored.outputs.len());
        for (name, path, hash_algorithm, hash) in stored.outputs {
            if environment_value(&stored.environment, &name) != Some(path.as_slice()) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid stored derivation",
                ));
            }
            expected_outputs.push((name.clone(), path.clone()));
            output_authorities.push(OutputAuthority {
                name,
                path,
                hash_algorithm,
                hash,
            });
        }
        let mut input_sources = stored.input_sources;
        input_sources.extend(
            stored
                .input_derivations
                .iter()
                .map(|(derivation, _)| derivation.clone()),
        );
        if stored.builder.starts_with(b"/nix/store/") {
            let builder_path = stored
                .builder
                .split(|byte| *byte == b'/')
                .take(4)
                .collect::<Vec<_>>()
                .join(&b'/');
            if !input_sources.contains(&builder_path) {
                input_sources.push(builder_path);
            }
        }
        let request = Self {
            derivation_path: derivation_path.to_vec(),
            expected_outputs,
            output_authorities,
            input_sources,
            system: system.to_owned(),
            required_system_features,
            builder: stored.builder,
            arguments: stored.arguments,
            environment: stored.environment,
        };
        request.validate_for_execution()?;
        Ok(request)
    }

    pub fn from_worker_request(
        request: &BuildDerivationRequest,
        backends: &[BackendTarget],
    ) -> io::Result<Self> {
        let environment = request.environment();
        let required_system_features = required_system_features(environment)?;
        let required_features = required_system_features
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>();
        let system = std::str::from_utf8(request.platform()).map_err(|_| unsupported_request())?;
        validate_builtin_builder(system, request.builder())?;
        if request.platform().is_empty()
            || !backends
                .iter()
                .any(|backend| backend.supports(system, &required_features))
        {
            return Err(unsupported_request());
        }
        let expected_name = derivation_name(request.drv_path()).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid BuildDerivation request",
            )
        })?;
        if let Some(system) = environment_value(environment, b"system")
            && system != request.platform()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid BuildDerivation system environment",
            ));
        }
        if let Some(builder) = environment_value(environment, b"builder")
            && builder != request.builder()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid BuildDerivation builder environment",
            ));
        }
        if let Some(name) = environment_value(environment, b"name")
            && name != expected_name
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid BuildDerivation name environment",
            ));
        }
        if request.outputs().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid BuildDerivation request",
            ));
        }
        let mut expected_outputs = Vec::with_capacity(request.outputs().len());
        let mut output_authorities = Vec::with_capacity(request.outputs().len());
        for output in request.outputs() {
            match environment_value(environment, output.name()) {
                Some(path) if path == output.path() => {}
                None if !output.hash_algorithm().is_empty() && !output.hash().is_empty() => {}
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid BuildDerivation output environment",
                    ));
                }
            }
            expected_outputs.push((output.name().to_vec(), output.path().to_vec()));
            output_authorities.push(OutputAuthority {
                name: output.name().to_vec(),
                path: output.path().to_vec(),
                hash_algorithm: output.hash_algorithm().to_vec(),
                hash: output.hash().to_vec(),
            });
        }
        let mut input_sources = request.input_sources().to_vec();
        input_sources.sort();
        input_sources.dedup();
        let admitted = Self {
            derivation_path: request.drv_path().to_vec(),
            expected_outputs,
            output_authorities,
            input_sources,
            system: system.to_owned(),
            required_system_features,
            builder: request.builder().to_vec(),
            arguments: request.arguments().to_vec(),
            environment: environment.to_vec(),
        };
        admitted.validate_for_execution()?;
        tracing::debug!(event = "worker.build.admission", source = "worker", derivation_path = %String::from_utf8_lossy(admitted.derivation_path()), input_count = admitted.input_sources.len(), output_count = admitted.expected_outputs.len(), required_feature_count = admitted.required_system_features.len());
        Ok(admitted)
    }

    pub fn validate_for_execution(&self) -> io::Result<()> {
        validate_builtin_builder(&self.system, &self.builder)?;
        if self.system == "builtin"
            && (self.output_authorities.len() != 1
                || self.output_authorities[0].name() != b"out"
                || self.output_authorities[0]
                    .expected_content_address()
                    .is_none())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unsupported builtin fetch output authority",
            ));
        }
        if self.derivation_path.is_empty()
            || self.builder.is_empty()
            || derivation_name(&self.derivation_path).is_none()
            || environment_value(&self.environment, b"system")
                .is_some_and(|system| system != self.system.as_bytes())
            || environment_value(&self.environment, b"builder")
                .is_some_and(|builder| builder != self.builder.as_slice())
            || environment_value(&self.environment, b"name")
                .is_some_and(|name| Some(name) != derivation_name(&self.derivation_path))
            || self.expected_outputs.is_empty()
            || self.output_authorities.len() != self.expected_outputs.len()
            || self
                .output_authorities
                .iter()
                .zip(&self.expected_outputs)
                .any(|(authority, (name, path))| authority.name != *name || authority.path != *path)
            || self
                .expected_outputs
                .iter()
                .zip(&self.output_authorities)
                .any(|((name, path), authority)| {
                    name.is_empty()
                        || path.is_empty()
                        || matches!(
                            environment_value(&self.environment, name),
                            Some(environment_path) if environment_path != path.as_slice()
                        )
                        || (environment_value(&self.environment, name).is_none()
                            && (authority.hash_algorithm.is_empty() || authority.hash.is_empty()))
                })
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid local execution specification",
            ));
        }
        Ok(())
    }

    pub fn shared_build_digest(&self) -> [u8; 32] {
        let mut digest = Sha256::new();
        digest.update(b"telchar-shared-build-v2\0");
        update_digest_bytes(&mut digest, &self.derivation_path);
        update_digest_output_authorities(&mut digest, &self.output_authorities);
        update_digest_values(&mut digest, &self.input_sources);
        update_digest_bytes(&mut digest, self.system.as_bytes());
        update_digest_strings(&mut digest, &self.required_system_features);
        update_digest_bytes(&mut digest, &self.builder);
        update_digest_values(&mut digest, &self.arguments);
        update_digest_pairs(&mut digest, &self.environment);
        digest.finalize().into()
    }

    /// Report only schema field names; request contents can contain credentials.
    pub(crate) fn differing_fields(&self, persisted: Option<&Self>) -> Vec<&'static str> {
        let Some(persisted) = persisted else {
            return vec!["build_request"];
        };
        let mut fields = Vec::new();
        for (name, differs) in [
            (
                "derivation_path",
                self.derivation_path != persisted.derivation_path,
            ),
            (
                "expected_outputs",
                self.expected_outputs != persisted.expected_outputs,
            ),
            (
                "output_authorities",
                self.output_authorities != persisted.output_authorities,
            ),
            (
                "input_sources",
                self.input_sources != persisted.input_sources,
            ),
            ("system", self.system != persisted.system),
            (
                "required_system_features",
                self.required_system_features != persisted.required_system_features,
            ),
            ("builder", self.builder != persisted.builder),
            ("arguments", self.arguments != persisted.arguments),
            ("environment", self.environment != persisted.environment),
        ] {
            if differs {
                fields.push(name);
            }
        }
        fields
    }

    pub fn shared_build_key(&self) -> String {
        let digest = self
            .shared_build_digest()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        format!(
            "{}:{digest}",
            String::from_utf8_lossy(&self.derivation_path)
        )
    }

    pub fn derivation_path(&self) -> &[u8] {
        &self.derivation_path
    }

    pub fn output_realizations(&self) -> io::Result<Vec<nix_worker_protocol::BuildOutput>> {
        outputs::realizations(self)
    }

    pub fn expected_outputs(&self) -> &[(Vec<u8>, Vec<u8>)] {
        &self.expected_outputs
    }

    pub fn output_authorities(&self) -> &[OutputAuthority] {
        &self.output_authorities
    }

    pub(crate) fn set_input_closure(&mut self, mut paths: Vec<Vec<u8>>) {
        paths.sort();
        paths.dedup();
        self.input_sources = paths;
    }

    pub fn input_sources(&self) -> &[Vec<u8>] {
        &self.input_sources
    }

    pub fn system(&self) -> &str {
        &self.system
    }

    /// Classification uses only the admitted specification, never client routing policy.
    /// Builtins take precedence if both signals are present, so each dispatch counts once.
    pub fn trivial_reason(&self) -> Option<TrivialBuildReason> {
        if self.builder.starts_with(b"builtin:") {
            return Some(TrivialBuildReason::Builtin);
        }
        let preferred = environment_value(&self.environment, b"preferLocalBuild") == Some(b"1")
            || environment_value(&self.environment, b"__json")
                .and_then(|value| serde_json::from_slice::<serde_json::Value>(value).ok())
                .is_some_and(|attrs| {
                    attrs
                        .get("preferLocalBuild")
                        .and_then(serde_json::Value::as_bool)
                        == Some(true)
                });
        preferred.then_some(TrivialBuildReason::PreferLocalBuild)
    }

    /// Nix defaults output substitution to allowed when the attribute is absent.
    pub fn allow_substitutes(&self) -> io::Result<bool> {
        if let Some(attrs) = environment_value(&self.environment, b"__json")
            .and_then(|value| serde_json::from_slice::<serde_json::Value>(value).ok())
        {
            return match attrs.get("allowSubstitutes") {
                Some(value) => value.as_bool().ok_or_else(unsupported_request),
                None => Ok(true),
            };
        }
        Ok(environment_value(&self.environment, b"allowSubstitutes")
            .is_none_or(|value| value == b"1"))
    }

    pub fn required_system_features(&self) -> &[String] {
        &self.required_system_features
    }

    pub fn builder(&self) -> &[u8] {
        &self.builder
    }

    pub fn arguments(&self) -> &[Vec<u8>] {
        &self.arguments
    }

    pub fn environment(&self) -> &[(Vec<u8>, Vec<u8>)] {
        &self.environment
    }
}

fn decode_hex(value: &[u8]) -> Option<Vec<u8>> {
    value
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            let high = (pair[0] as char).to_digit(16)? as u8;
            let low = (pair[1] as char).to_digit(16)? as u8;
            Some((high << 4) | low)
        })
        .collect()
}

pub(crate) fn encode_nix_base32(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 32] = b"0123456789abcdfghijklmnpqrsvwxyz";
    let length = (bytes.len() * 8).div_ceil(5);
    let mut encoded = String::with_capacity(length);
    for index in (0..length).rev() {
        let bit = index * 5;
        let byte = bit / 8;
        let shift = bit % 8;
        let value = (bytes[byte] >> shift)
            | if shift == 0 {
                0
            } else {
                bytes.get(byte + 1).copied().unwrap_or_default() << (8 - shift)
            };
        encoded.push(ALPHABET[(value & 0x1f) as usize] as char);
    }
    encoded
}

fn update_digest_strings(digest: &mut Sha256, values: &[String]) {
    digest.update((values.len() as u64).to_le_bytes());
    for value in values {
        update_digest_bytes(digest, value.as_bytes());
    }
}

fn update_digest_values(digest: &mut Sha256, values: &[Vec<u8>]) {
    digest.update((values.len() as u64).to_le_bytes());
    for value in values {
        update_digest_bytes(digest, value);
    }
}

fn update_digest_output_authorities(digest: &mut Sha256, values: &[OutputAuthority]) {
    digest.update((values.len() as u64).to_le_bytes());
    for value in values {
        update_digest_bytes(digest, &value.name);
        update_digest_bytes(digest, &value.path);
        update_digest_bytes(digest, &value.hash_algorithm);
        update_digest_bytes(digest, &value.hash);
    }
}

fn update_digest_pairs(digest: &mut Sha256, values: &[(Vec<u8>, Vec<u8>)]) {
    digest.update((values.len() as u64).to_le_bytes());
    for (name, value) in values {
        update_digest_bytes(digest, name);
        update_digest_bytes(digest, value);
    }
}

fn update_digest_bytes(digest: &mut Sha256, value: &[u8]) {
    digest.update((value.len() as u64).to_le_bytes());
    digest.update(value);
}

impl fmt::Debug for BuildRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("BuildRequest")
            .field("derivation_path", &self.derivation_path)
            .field("expected_outputs", &self.expected_outputs)
            .field("output_authorities", &self.output_authorities)
            .field("input_sources", &self.input_sources)
            .field("system", &self.system)
            .field("required_system_features", &self.required_system_features)
            .field("builder", &self.builder)
            .field("argument_count", &self.arguments.len())
            .field("environment_count", &self.environment.len())
            .finish()
    }
}

fn required_system_features(environment: &[(Vec<u8>, Vec<u8>)]) -> io::Result<Vec<String>> {
    // Nix serializes __structuredAttrs derivations under the __json env key.
    // Apply the same feature bounds to both encodings before backend eligibility.
    let structured = environment_value(environment, b"__json")
        .and_then(|value| serde_json::from_slice::<serde_json::Value>(value).ok());
    let values: Vec<&str> = if let Some(attrs) = structured.as_ref() {
        match attrs.get("requiredSystemFeatures") {
            Some(value) => value
                .as_array()
                .ok_or_else(unsupported_request)?
                .iter()
                .map(|value| value.as_str().ok_or_else(unsupported_request))
                .collect::<io::Result<_>>()?,
            None => Vec::new(),
        }
    } else if let Some(value) = environment_value(environment, b"requiredSystemFeatures") {
        std::str::from_utf8(value)
            .map_err(|_| unsupported_request())?
            .split_ascii_whitespace()
            .collect()
    } else {
        Vec::new()
    };
    let mut features = BTreeSet::new();
    for feature in values {
        if features.len() >= MAXIMUM_REQUIRED_SYSTEM_FEATURES
            || feature.is_empty()
            || feature.len() > MAXIMUM_REQUIRED_SYSTEM_FEATURE_BYTES
            || !feature.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b'+')
            })
            || !features.insert(feature.to_owned())
        {
            return Err(unsupported_request());
        }
    }
    Ok(features.into_iter().collect())
}

fn validate_builtin_builder(system: &str, builder: &[u8]) -> io::Result<()> {
    if (system == "builtin" || builder.starts_with(b"builtin:"))
        && (system != "builtin" || builder != b"builtin:fetchurl")
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "unsupported builtin derivation builder",
        ));
    }
    Ok(())
}

fn unsupported_request() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "unsupported BuildDerivation request",
    )
}

fn environment_value<'a>(environment: &'a [(Vec<u8>, Vec<u8>)], key: &[u8]) -> Option<&'a [u8]> {
    environment
        .iter()
        .find(|(environment_key, _)| environment_key == key)
        .map(|(_, value)| value.as_slice())
}

fn derivation_name(path: &[u8]) -> Option<&[u8]> {
    let name = path.rsplit(|byte| *byte == b'/').next()?;
    let name = name.strip_suffix(b".drv")?;
    name.get(33..)
}
