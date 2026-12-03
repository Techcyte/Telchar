//! Constructs configured backend executors and dispatches admitted builds to the selected target.

#[cfg(test)]
mod admission_tests {
    use super::*;
    use std::io::{Read, Write};

    #[test]
    fn autoscaling_capacity_tracks_shared_permits_across_reload() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("service.toml");
        std::fs::write(&path, "route_trivial_local = false\n[backends.local]\nname = 'local'\nsystem = 'x86_64-linux'\nmaximum_concurrent_builds = 2\n").unwrap();
        let config = ServiceConfig::load_with_environment(&path, |_| None).unwrap();
        let initial = ConfiguredBackends::new(&config, None).unwrap();
        let permit = initial
            .inner
            .pool
            .acquire_target("local", std::time::Duration::ZERO)
            .unwrap();
        let replacement = ConfiguredBackends::new(&config, None)
            .unwrap()
            .retain_runtime_state(&config, &initial)
            .unwrap();
        for generation in [&initial, &replacement] {
            let capacity = generation.capacity_snapshot();
            assert_eq!(capacity.len(), 1);
            assert_eq!((capacity[0].1, capacity[0].2, capacity[0].3), (2, 1, true));
        }
        drop(permit);
        assert_eq!(replacement.capacity_snapshot()[0].2, 0);
    }

    #[test]
    fn reload_preserves_occupied_objects_and_consumed_rate_tokens() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("service.toml");
        std::fs::write(&path, "route_trivial_local = false\n[backends.local]\nname = \"local\"\nsystem = \"x86_64-linux\"\nmaximum_concurrent_builds = 1\n").unwrap();
        let mut config = ServiceConfig::load_from_default(&path).unwrap();
        let limits = crate::service::transfer_limits::TransferLimits {
            maximum_active_inbound_objects: 1,
            inbound_rate_bytes_per_second: 1,
            inbound_burst_bytes: 1,
            ..Default::default()
        };
        let admission = crate::service::transfer_limits::ObjectAdmissionState::new(&limits);
        let held = admission.admit_inbound().unwrap();
        let mut budget = crate::service::transfer_limits::TransferBudget::new(1);
        let mut frontend = crate::service::transfer_limits::LimitedReader::with_rate(
            std::io::Cursor::new([1]),
            1,
            &mut budget,
            admission.rates(),
        );
        frontend.read_exact(&mut [0]).unwrap();
        let initial = ConfiguredBackends::new(&config, None)
            .unwrap()
            .with_object_admission(admission.clone());
        let mut health = crate::service::daemon_services::StaticSshHealthService::start(
            initial.static_ssh_health(),
            std::time::Duration::from_secs(60),
        )
        .unwrap();
        let backends = ReloadableBackends::new(initial.clone());
        crate::service::config_reload::BackendReload::prepare_config(
            &config,
            config.clone(),
            None,
            None,
            std::time::Duration::from_secs(60),
        )
        .unwrap()
        .apply(&mut config, &backends, &mut health)
        .unwrap();
        for generation in [initial, backends.snapshot()] {
            assert!(generation.inner.object_admission.admit_inbound().is_err());
            let mut destination = Vec::new();
            let mut backend = crate::service::transfer_limits::RateWriter::new(
                &mut destination,
                generation.inner.object_admission.rates(),
                true,
            );
            assert_eq!(
                backend.write_all(&[2]).unwrap_err().to_string(),
                "transfer rate limit exceeded"
            );
            assert!(destination.is_empty());
        }
        drop(held);
        assert!(
            backends
                .snapshot()
                .inner
                .object_admission
                .admit_inbound()
                .is_ok()
        );
        health.shutdown().unwrap();
    }
}

use std::collections::BTreeSet;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use crate::backend::{
    BackendCapabilities, BackendKind, BackendPool, BuildBackend, BuildExecution, BuildResult,
};
use crate::service::config::{NomadBackendConfig, ServiceConfig, StaticSshBackendConfig};
use crate::store::daemon::GatewayStoreEndpoint;

#[derive(Clone)]
pub struct ConfiguredBackends {
    inner: Arc<ConfiguredBackendsInner>,
}

struct ConfiguredBackendsInner {
    pool: BackendPool,
    trivial_pool: Option<BackendPool>,
    trivial_only_backend: Option<String>,
    object_admission: crate::service::transfer_limits::ObjectAdmissionState,
    uncertain_nomad_permits: Arc<std::sync::Mutex<Vec<crate::backend::BackendPermit>>>,
    nomad_obligations:
        Arc<std::sync::Mutex<std::collections::BTreeMap<i64, crate::backend::BackendPermit>>>,
    nomad_cleanup_cursor: Arc<std::sync::Mutex<Option<i64>>>,
    adopted_nomad_executions: Arc<std::sync::Mutex<BTreeSet<(String, String, String)>>>,
    producer_eligibility: Arc<RwLock<ProducerEligibility>>,
    permit_wait: std::time::Duration,
    gateway_store: Option<GatewayStoreEndpoint>,
    local_build_helper: Option<PathBuf>,
    static_ssh: Vec<StaticSshBackendConfig>,
    static_ssh_connections:
        std::collections::BTreeMap<String, crate::backend::static_ssh::ConnectionPool>,
    static_ssh_health: crate::backend::static_ssh::StaticSshHealth,
    schedulable_static_ssh: Arc<RwLock<BTreeSet<String>>>,
    nomad: Vec<NomadBackendConfig>,
}

#[derive(Clone)]
struct ProducerEligibility {
    enabled: bool,
    targets: Vec<crate::backend::BackendTarget>,
    trivial_target: Option<crate::backend::BackendTarget>,
    trivial_only: Option<String>,
    health: crate::backend::static_ssh::StaticSshHealth,
    scheduling: Arc<RwLock<BTreeSet<String>>>,
}

impl ProducerEligibility {
    fn available(
        &self,
        system: &str,
        features: &[String],
        trivial: bool,
        producers: &[crate::persistence::OutputProducer],
    ) -> bool {
        if !self.enabled {
            return false;
        }
        let features = features.iter().map(String::as_str).collect::<Vec<_>>();
        let trivial_target = self
            .trivial_target
            .as_ref()
            .filter(|target| trivial && target.supports(system, &features));
        self.targets.iter().any(|target| {
            target.supports(system, &features)
                && trivial_target.map_or_else(
                    || self.trivial_only.as_deref() != Some(target.name()),
                    |trivial| trivial == target,
                )
                && (target.kind() != BackendKind::StaticSsh
                    || (self
                        .scheduling
                        .read()
                        .unwrap_or_else(|p| p.into_inner())
                        .contains(target.name())
                        && self.health.is_ready(target.name())))
                && producers.iter().any(|producer| {
                    producer.backend_name == target.name()
                        && producer.backend_kind == target.kind()
                        && (target.kind() != BackendKind::Nomad
                            || producer
                                .location
                                .as_deref()
                                .is_some_and(crate::nomad::backend::valid_nomad_identity))
                })
        })
    }
}

impl ConfiguredBackends {
    pub fn new(
        config: &ServiceConfig,
        gateway_store: impl Into<Option<GatewayStoreEndpoint>>,
    ) -> io::Result<Self> {
        let health =
            crate::backend::static_ssh::StaticSshHealth::probe_all(config.static_ssh_backends());
        Self::with_health(config, gateway_store, None, health)
    }

    pub fn with_local_build_helper(
        config: &ServiceConfig,
        gateway_store: impl Into<Option<GatewayStoreEndpoint>>,
        local_build_helper: Option<PathBuf>,
    ) -> io::Result<Self> {
        let health =
            crate::backend::static_ssh::StaticSshHealth::probe_all(config.static_ssh_backends());
        Self::with_health(config, gateway_store, local_build_helper, health)
    }

    pub fn with_health(
        config: &ServiceConfig,
        gateway_store: impl Into<Option<GatewayStoreEndpoint>>,
        local_build_helper: Option<PathBuf>,
        static_ssh_health: crate::backend::static_ssh::StaticSshHealth,
    ) -> io::Result<Self> {
        let schedulable_static_ssh = Arc::new(RwLock::new(
            config
                .static_ssh_backends()
                .iter()
                .map(|backend| backend.target().name().to_owned())
                .collect(),
        ));
        Self::with_health_and_scheduling(
            config,
            gateway_store,
            local_build_helper,
            static_ssh_health,
            schedulable_static_ssh,
        )
    }

    pub fn with_health_and_scheduling(
        config: &ServiceConfig,
        gateway_store: impl Into<Option<GatewayStoreEndpoint>>,
        local_build_helper: Option<PathBuf>,
        static_ssh_health: crate::backend::static_ssh::StaticSshHealth,
        schedulable_static_ssh: Arc<RwLock<BTreeSet<String>>>,
    ) -> io::Result<Self> {
        Self::with_static_ssh_inventory_and_health(
            config,
            config.static_ssh_backends().to_vec(),
            gateway_store,
            local_build_helper,
            static_ssh_health,
            schedulable_static_ssh,
        )
    }

    pub fn with_static_ssh_inventory(
        config: &ServiceConfig,
        static_ssh: Vec<StaticSshBackendConfig>,
        gateway_store: impl Into<Option<GatewayStoreEndpoint>>,
        local_build_helper: Option<PathBuf>,
    ) -> io::Result<Self> {
        let health = crate::backend::static_ssh::StaticSshHealth::probe_all(&static_ssh);
        let scheduling = Arc::new(RwLock::new(
            static_ssh
                .iter()
                .map(|backend| backend.target().name().to_owned())
                .collect(),
        ));
        Self::with_static_ssh_inventory_and_health(
            config,
            static_ssh,
            gateway_store,
            local_build_helper,
            health,
            scheduling,
        )
    }

    pub(crate) fn with_static_ssh_inventory_and_health(
        config: &ServiceConfig,
        static_ssh: Vec<StaticSshBackendConfig>,
        gateway_store: impl Into<Option<GatewayStoreEndpoint>>,
        local_build_helper: Option<PathBuf>,
        static_ssh_health: crate::backend::static_ssh::StaticSshHealth,
        schedulable_static_ssh: Arc<RwLock<BTreeSet<String>>>,
    ) -> io::Result<Self> {
        Self::compose(
            config,
            static_ssh,
            gateway_store.into(),
            local_build_helper,
            static_ssh_health,
            schedulable_static_ssh,
        )
    }

    fn compose(
        config: &ServiceConfig,
        static_ssh: Vec<StaticSshBackendConfig>,
        gateway_store: Option<GatewayStoreEndpoint>,
        local_build_helper: Option<PathBuf>,
        static_ssh_health: crate::backend::static_ssh::StaticSshHealth,
        schedulable_static_ssh: Arc<RwLock<BTreeSet<String>>>,
    ) -> io::Result<Self> {
        let mut targets = Vec::new();
        let mut maximums = Vec::new();
        if let Some(local) = config.local_backend() {
            targets.push(local.target().clone());
            maximums.push(local.maximum_concurrent_builds());
        }
        for backend in &static_ssh {
            targets.push(backend.target().clone());
            maximums.push(backend.maximum_concurrent_builds());
        }
        for backend in config.nomad_backends() {
            targets.push(backend.target().clone());
            maximums.push(backend.maximum_concurrent_builds());
        }
        Ok(Self {
            inner: Arc::new(ConfiguredBackendsInner {
                producer_eligibility: Arc::new(RwLock::new(ProducerEligibility {
                    enabled: config.producer_affinity_priority(),
                    targets: targets.clone(),
                    trivial_target: targets
                        .iter()
                        .find(|target| {
                            config.route_trivial_local()
                                && Some(target.name()) == config.local_trivial_backend()
                        })
                        .cloned(),
                    trivial_only: config
                        .local_backend()
                        .filter(|local| local.trivial_only())
                        .map(|local| local.target().name().to_owned()),
                    health: static_ssh_health.clone(),
                    scheduling: Arc::clone(&schedulable_static_ssh),
                })),
                trivial_pool: if config.route_trivial_local() {
                    let local = targets
                        .iter()
                        .find(|target| Some(target.name()) == config.local_trivial_backend())
                        .ok_or_else(|| io::Error::other("trivial local backend is unavailable"))?;
                    Some(BackendPool::new_trivial(
                        local.clone(),
                        config.local_trivial_slots(),
                    )?)
                } else {
                    None
                },
                trivial_only_backend: config
                    .local_backend()
                    .filter(|local| local.trivial_only())
                    .map(|local| local.target().name().to_owned()),
                pool: BackendPool::new(targets, maximums)?,
                object_admission: crate::service::transfer_limits::ObjectAdmissionState::new(
                    &crate::service::transfer_limits::TransferLimits::from_environment()?,
                ),
                uncertain_nomad_permits: Arc::new(std::sync::Mutex::new(Vec::new())),
                nomad_obligations: Arc::new(std::sync::Mutex::new(
                    std::collections::BTreeMap::new(),
                )),
                nomad_cleanup_cursor: Arc::new(std::sync::Mutex::new(None)),
                adopted_nomad_executions: Arc::new(std::sync::Mutex::new(BTreeSet::new())),

                permit_wait: config.backend_permit_wait(),
                gateway_store,
                local_build_helper,
                static_ssh_connections: static_ssh
                    .iter()
                    .map(|config| {
                        (
                            config.target().name().to_owned(),
                            crate::backend::static_ssh::ConnectionPool::new(
                                config.maximum_connections(),
                            ),
                        )
                    })
                    .collect(),
                static_ssh,
                static_ssh_health,
                schedulable_static_ssh,
                nomad: config.nomad_backends().to_vec(),
            }),
        })
    }

    pub fn with_object_admission(
        mut self,
        admission: crate::service::transfer_limits::ObjectAdmissionState,
    ) -> Self {
        Arc::get_mut(&mut self.inner)
            .expect("exclusive routing construction")
            .object_admission = admission;
        self
    }

    pub(crate) fn retain_runtime_state(
        self,
        config: &ServiceConfig,
        current: &Self,
    ) -> io::Result<Self> {
        let mut replacement = Self::compose(
            config,
            self.inner.static_ssh.clone(),
            self.inner.gateway_store.clone(),
            self.inner.local_build_helper.clone(),
            self.inner.static_ssh_health.clone(),
            Arc::clone(&self.inner.schedulable_static_ssh),
        )?;
        let inner = Arc::get_mut(&mut replacement.inner).expect("exclusive routing construction");
        inner.pool = inner.pool.clone().retain_capacity(&current.inner.pool)?;
        if let (Some(desired), Some(current)) =
            (inner.trivial_pool.take(), &current.inner.trivial_pool)
        {
            inner.trivial_pool = Some(desired.retain_capacity(current)?);
        }
        inner.producer_eligibility = Arc::clone(&current.inner.producer_eligibility);
        inner.object_admission = current.inner.object_admission.clone();
        inner.nomad_obligations = Arc::clone(&current.inner.nomad_obligations);
        inner.nomad_cleanup_cursor = Arc::clone(&current.inner.nomad_cleanup_cursor);
        inner.adopted_nomad_executions = Arc::clone(&current.inner.adopted_nomad_executions);
        inner.uncertain_nomad_permits = Arc::clone(&current.inner.uncertain_nomad_permits);
        Ok(replacement)
    }

    pub fn targets(&self) -> impl Iterator<Item = &crate::backend::BackendTarget> {
        self.inner.pool.targets()
    }

    pub(crate) fn capacity_snapshot(
        &self,
    ) -> Vec<(
        crate::backend::BackendTarget,
        usize,
        usize,
        bool,
        &'static str,
    )> {
        let capacity = self
            .inner
            .pool
            .capacity_snapshot()
            .into_iter()
            .filter(|(target, _, _)| {
                self.inner.trivial_only_backend.as_deref() != Some(target.name())
            })
            .map(|(target, maximum, active)| (target, maximum, active, "ordinary"))
            .chain(
                self.inner
                    .trivial_pool
                    .iter()
                    .flat_map(|pool| pool.capacity_snapshot())
                    .map(|(target, maximum, active)| (target, maximum, active, "trivial")),
            );
        let schedulable = self
            .inner
            .schedulable_static_ssh
            .read()
            .unwrap_or_else(|p| p.into_inner());
        capacity
            .map(|(target, maximum, active, capacity_class)| {
                let healthy = target.kind() != BackendKind::StaticSsh
                    || (schedulable.contains(target.name())
                        && self.inner.static_ssh_health.is_ready(target.name()));
                (target, maximum, active, healthy, capacity_class)
            })
            .collect()
    }

    pub(crate) fn reserve_shared_node(
        &self,
        name: &str,
        build: &crate::build::BuildRequest,
    ) -> io::Result<Option<crate::backend::BackendPermit>> {
        let features = build
            .required_system_features()
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>();
        if !self.inner.nomad.iter().any(|config| {
            config.target().name() == name
                && config.shared_node_store()
                && config.target().supports(build.system(), &features)
        }) {
            return Ok(None);
        }
        match self
            .inner
            .pool
            .acquire_target(name, std::time::Duration::ZERO)
        {
            Ok(permit) => Ok(Some(permit)),
            Err(error) if error.kind() == io::ErrorKind::TimedOut => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(crate) fn reserve_collecting_host(
        &self,
        name: &str,
        build: &crate::build::BuildRequest,
    ) -> io::Result<Option<crate::backend::BackendPermit>> {
        let features = build
            .required_system_features()
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>();
        if !self.inner.pool.targets().any(|target| {
            target.name() == name
                && target.kind() == BackendKind::StaticSsh
                && target.supports(build.system(), &features)
        }) || !self.inner.static_ssh_health.is_ready(name)
            || !self
                .inner
                .schedulable_static_ssh
                .read()
                .unwrap_or_else(|p| p.into_inner())
                .contains(name)
        {
            return Ok(None);
        }
        match self
            .inner
            .pool
            .acquire_target(name, std::time::Duration::ZERO)
        {
            Ok(permit) => Ok(Some(permit)),
            Err(error) if error.kind() == io::ErrorKind::TimedOut => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub fn static_ssh_health(&self) -> crate::backend::static_ssh::StaticSshHealth {
        self.inner.static_ssh_health.clone()
    }

    pub fn static_ssh_scheduling(&self) -> Arc<RwLock<BTreeSet<String>>> {
        Arc::clone(&self.inner.schedulable_static_ssh)
    }

    pub fn reconcile_nomad_capacity(
        &self,
        database: &crate::persistence::Database,
    ) -> io::Result<()> {
        database.wait_for_ownership()?;
        let mut cursor = self
            .inner
            .nomad_cleanup_cursor
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let Some(budget) = self
            .inner
            .nomad
            .iter()
            .map(|config| config.cleanup_timeout())
            .min()
        else {
            return Ok(());
        };
        let deadline = std::time::Instant::now() + budget;
        let mut attempts = self
            .inner
            .nomad_obligations
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .keys()
            .copied()
            .collect::<Vec<_>>();
        if let Some(after) = *cursor {
            let start = attempts.partition_point(|id| *id <= after);
            attempts.rotate_left(start);
        }
        for attempt_id in attempts {
            if std::time::Instant::now() >= deadline {
                break;
            }
            *cursor = Some(attempt_id);
            let attempt = crate::persistence::read_shared_build_attempt_by_id(database, attempt_id)
                .map_err(|error| io::Error::other(error.to_string()))?
                .ok_or_else(|| io::Error::other("obligated Nomad attempt is missing"))?;
            let identity = (
                attempt.derivation_path.clone(),
                attempt.backend_name.clone(),
                attempt.backend_execution_id.clone().ok_or_else(|| {
                    io::Error::other("obligated Nomad execution identity is missing")
                })?,
            );
            if self
                .inner
                .adopted_nomad_executions
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .contains(&identity)
            {
                let build =
                    crate::persistence::read_shared_build(database, &attempt.derivation_path)
                        .map_err(io::Error::other)?;
                let current = crate::persistence::read_shared_build_attempt(
                    database,
                    &attempt.derivation_path,
                )
                .map_err(io::Error::other)?;
                // Retained capacity is also a liability for live adopted work, not
                // a cancellation request. Only protect its exact current identity.
                if current
                    .as_ref()
                    .is_some_and(|current| current.attempt_id == attempt_id)
                    && build.as_ref().is_some_and(|build| {
                        matches!(
                            build.state,
                            crate::persistence::SharedBuildState::Running
                                | crate::persistence::SharedBuildState::Collecting
                                | crate::persistence::SharedBuildState::Provisional
                        ) && build.backend_name == attempt.backend_name
                            && build.backend_kind == attempt.backend_kind
                            && build.backend_execution_id == attempt.backend_execution_id
                    })
                {
                    continue;
                }
                self.inner
                    .adopted_nomad_executions
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(&identity);
            }
            let backend = attempt.backend_name;
            let job = attempt
                .backend_execution_id
                .ok_or_else(|| io::Error::other("obligated Nomad execution identity is missing"))?;
            let config = self
                .inner
                .nomad
                .iter()
                .find(|config| config.target().name() == backend)
                .ok_or_else(|| io::Error::other("obligated Nomad backend is not configured"))?;
            database.wait_for_ownership()?;
            let cleanup = crate::nomad::backend::NomadClient::new(config.clone())?
                .execution_cleanup_before(&job, deadline);
            let complete = match cleanup {
                Ok(complete) => complete,
                Err(error) if crate::nomad::diagnostics::transient_cleanup_failure(&error) => {
                    tracing::warn!(
                        event = "nomad.cleanup.deferred",
                        backend_name = backend,
                        attempt_id,
                        "Nomad cleanup deferred while execution liability remains retained"
                    );
                    continue;
                }
                Err(error) => return Err(error),
            };
            if complete {
                crate::persistence::resolve_nomad_execution_obligation(database, attempt_id)
                    .map_err(|error| io::Error::other(error.to_string()))?;
                self.inner
                    .nomad_obligations
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(&attempt_id);
                self.inner
                    .adopted_nomad_executions
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(&identity);
            }
        }
        Ok(())
    }

    pub fn restore_nomad_capacity(
        &self,
        database: &crate::persistence::Database,
    ) -> io::Result<()> {
        let pending = crate::persistence::read_nomad_execution_obligations(database)
            .map_err(|error| io::Error::other(error.to_string()))?;
        let mut retained = self
            .inner
            .nomad_obligations
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        retained.retain(|attempt_id, _| pending.iter().any(|(id, _)| id == attempt_id));
        for (attempt_id, backend) in pending {
            if let std::collections::btree_map::Entry::Vacant(entry) = retained.entry(attempt_id) {
                entry.insert(self.inner.pool.restore_target(&backend)?);
            }
        }
        Ok(())
    }

    pub fn executor(
        &self,
        database: crate::persistence::Database,
        shared_builds: Arc<crate::shared_build::SharedBuildRegistry>,
    ) -> io::Result<BackendExecutor> {
        Ok(BackendExecutor {
            backends: self.clone(),
            database,
            shared_builds,
        })
    }
}

#[derive(Clone)]
pub struct ReloadableBackends {
    current: Arc<RwLock<ConfiguredBackends>>,
}

impl ReloadableBackends {
    pub fn new(backends: ConfiguredBackends) -> Self {
        Self {
            current: Arc::new(RwLock::new(backends)),
        }
    }

    pub fn snapshot(&self) -> ConfiguredBackends {
        self.current
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn disable_static_ssh_not_in(&self, desired: &BTreeSet<String>) {
        let scheduling = self.snapshot().static_ssh_scheduling();
        scheduling
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(|name| desired.contains(name));
    }

    pub fn replace(&self, backends: ConfiguredBackends) {
        // Publish current eligibility to queued executions holding an older generation.
        {
            let mut eligibility = backends
                .inner
                .producer_eligibility
                .write()
                .unwrap_or_else(|p| p.into_inner());
            eligibility.targets = backends.targets().cloned().collect();
            eligibility.health = backends.inner.static_ssh_health.clone();
            eligibility.scheduling = Arc::clone(&backends.inner.schedulable_static_ssh);
        }
        *self
            .current
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = backends;
    }
}

impl crate::shared_build::recovery::RecoveryBackend for ConfiguredBackends {
    fn capabilities(&self, backend_name: &str) -> Option<(BackendKind, BackendCapabilities)> {
        self.inner
            .pool
            .targets()
            .find(|target| target.name() == backend_name)
            .map(|target| (target.kind(), target.capabilities()))
    }

    fn recover_outputs(&mut self, build: &crate::persistence::SharedBuild) -> io::Result<bool> {
        let config = self
            .inner
            .static_ssh
            .iter()
            .find(|config| config.target().name() == build.backend_name)
            .ok_or_else(|| io::Error::other("static SSH backend is not configured"))?;
        let gateway_store = self
            .inner
            .gateway_store
            .as_ref()
            .ok_or_else(|| io::Error::other("gateway store endpoint is not configured"))?;
        crate::backend::static_ssh::recover_outputs(
            config,
            gateway_store,
            &build.expected_outputs,
            std::time::Duration::from_secs(10),
            self.inner.object_admission.clone(),
        )?;
        Ok(true)
    }

    fn cancel(&mut self, build: &crate::persistence::SharedBuild) -> io::Result<bool> {
        let config = self
            .inner
            .nomad
            .iter()
            .find(|config| config.target().name() == build.backend_name)
            .ok_or_else(|| io::Error::other("Nomad backend is not configured"))?;
        let execution_id = build
            .backend_execution_id
            .as_deref()
            .ok_or_else(|| io::Error::other("Nomad execution identity is unavailable"))?;
        crate::nomad::backend::NomadClient::new(config.clone())?
            .execution_cleanup_complete(execution_id)
    }

    fn adopt(
        &mut self,
        build: &crate::persistence::SharedBuild,
    ) -> io::Result<crate::shared_build::recovery::AdoptedExecution> {
        let config = self
            .inner
            .nomad
            .iter()
            .find(|config| config.target().name() == build.backend_name)
            .ok_or_else(|| io::Error::other("Nomad backend is not configured"))?;
        let execution_id = build
            .backend_execution_id
            .as_deref()
            .ok_or_else(|| io::Error::other("Nomad execution identity is unavailable"))?;
        let state =
            crate::nomad::backend::NomadClient::new(config.clone())?.status(execution_id)?;
        if matches!(
            state,
            crate::nomad::backend::NomadExecutionState::Pending
                | crate::nomad::backend::NomadExecutionState::Placed
                | crate::nomad::backend::NomadExecutionState::Succeeded
        ) {
            self.inner
                .adopted_nomad_executions
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert((
                    build.derivation_path.clone(),
                    build.backend_name.clone(),
                    execution_id.to_owned(),
                ));
        }
        match state {
            crate::nomad::backend::NomadExecutionState::Pending
            | crate::nomad::backend::NomadExecutionState::Placed => {
                Ok(crate::shared_build::recovery::AdoptedExecution::Monitoring)
            }
            crate::nomad::backend::NomadExecutionState::Succeeded => {
                Ok(crate::shared_build::recovery::AdoptedExecution::Succeeded)
            }
            crate::nomad::backend::NomadExecutionState::Failed => {
                Ok(crate::shared_build::recovery::AdoptedExecution::Failed)
            }
            crate::nomad::backend::NomadExecutionState::Missing => {
                Ok(crate::shared_build::recovery::AdoptedExecution::Missing)
            }
        }
    }
}

pub struct BackendExecutor {
    backends: ConfiguredBackends,
    database: crate::persistence::Database,
    shared_builds: Arc<crate::shared_build::SharedBuildRegistry>,
}

impl BackendExecutor {
    // Keep the full inventory for admission and exact-target recovery, but never
    // expose dedicated-only local capacity to ordinary routing or execution.
    fn ordinary_target(&self, target: &crate::backend::BackendTarget) -> bool {
        self.backends.inner.trivial_only_backend.as_deref() != Some(target.name())
    }

    fn trivial_pool(
        &self,
        build: &crate::build::BuildRequest,
        required_features: &[&str],
    ) -> Option<&BackendPool> {
        self.backends.inner.trivial_pool.as_ref().filter(|pool| {
            build.trivial_reason().is_some()
                && pool
                    .targets()
                    .any(|target| target.supports(build.system(), required_features))
        })
    }

    fn reserve_with_producers(
        &self,
        system: &str,
        required_features: &[&str],
        producers: &[crate::persistence::OutputProducer],
        request_backend_counts: &std::collections::BTreeMap<String, usize>,
    ) -> io::Result<Option<crate::backend::BackendPermit>> {
        if !self.backends.targets().any(|target| {
            self.ordinary_target(target) && target.supports(system, required_features)
        }) {
            crate::service::metrics::backend_selection(
                None,
                None,
                "failed",
                Some("no_compatible_backend"),
            );
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "compatible backend is unavailable",
            ));
        }
        self.backends
            .inner
            .pool
            .acquire_placement_where(
                system,
                required_features,
                self.backends.inner.permit_wait,
                |target| {
                    self.ordinary_target(target)
                        && (target.kind() != BackendKind::StaticSsh
                            || (self
                                .backends
                                .inner
                                .schedulable_static_ssh
                                .read()
                                .unwrap_or_else(|poisoned| poisoned.into_inner())
                                .contains(target.name())
                                && self
                                    .backends
                                    .inner
                                    .static_ssh_health
                                    .is_ready(target.name())))
                },
                |target| {
                    let bytes = producers
                        .iter()
                        .filter(|producer| {
                            producer.backend_name == target.name()
                                && producer.backend_kind == target.kind()
                        })
                        .fold(0_u64, |bytes, producer| {
                            bytes.saturating_add(producer.nar_size)
                        });
                    if request_backend_counts.values().any(|count| *count > 0) {
                        let (count, bytes, priority) =
                            request_placement_rank(target, request_backend_counts, bytes);
                        (count, bytes, u64::from(priority))
                    } else {
                        (0, u64::from(target.selection_priority()), bytes)
                    }
                },
            )
            .map(Some)
    }
}

impl BuildBackend for BackendExecutor {
    fn producer_affinity_available(
        &self,
        execution: &BuildExecution<'_>,
    ) -> Box<dyn Fn() -> bool + Send + Sync> {
        let eligibility = Arc::clone(&self.backends.inner.producer_eligibility);
        let producers = execution.producers().to_vec();
        let system = execution.build().system().to_owned();
        let features = execution.build().required_system_features().to_vec();
        let trivial = execution.build().trivial_reason().is_some();
        Box::new(move || {
            eligibility
                .read()
                .unwrap_or_else(|p| p.into_inner())
                .available(&system, &features, trivial, &producers)
        })
    }

    fn compatible_live_log_queue_bytes(&self, system: &str, required_features: &[&str]) -> usize {
        self.backends
            .inner
            .pool
            .targets()
            .filter(|target| target.supports(system, required_features))
            .map(|target| self.live_log_queue_bytes(target))
            .max()
            .unwrap_or(1)
    }

    fn live_log_queue_bytes(&self, target: &crate::backend::BackendTarget) -> usize {
        if target.kind() != BackendKind::Nomad {
            return 64 * 1024;
        }
        self.backends
            .inner
            .nomad
            .iter()
            .find(|config| config.target().name() == target.name())
            .map(|config| config.transfer_limits().live_log_queue_bytes())
            .unwrap_or(1)
    }

    fn execution_id(
        &self,
        target: &crate::backend::BackendTarget,
        shared_build_key: &[u8],
    ) -> io::Result<Option<String>> {
        match target.kind() {
            BackendKind::Nomad => {
                let config = self
                    .backends
                    .inner
                    .nomad
                    .iter()
                    .find(|config| config.target().name() == target.name())
                    .ok_or_else(|| io::Error::other("selected backend is not configured"))?;
                Ok(Some(crate::nomad::backend::deterministic_job_name(
                    config,
                    shared_build_key,
                )))
            }
            BackendKind::Local | BackendKind::StaticSsh => Ok(None),
        }
    }

    fn reserve_target(
        &self,
        system: &str,
        required_features: &[&str],
    ) -> io::Result<Option<crate::backend::BackendPermit>> {
        self.reserve_with_producers(
            system,
            required_features,
            &[],
            &std::collections::BTreeMap::new(),
        )
    }

    fn reserve_build(
        &self,
        execution: &BuildExecution<'_>,
        required_features: &[&str],
    ) -> io::Result<Option<crate::backend::BackendPermit>> {
        if let Some(pool) = self.trivial_pool(execution.build(), required_features) {
            return pool
                .acquire(
                    execution.build().system(),
                    required_features,
                    self.backends.inner.permit_wait,
                )
                .map(Some);
        }
        self.reserve_with_producers(
            execution.build().system(),
            required_features,
            execution.producers(),
            execution.request_backend_counts(),
        )
    }

    fn selected_build_target(
        &self,
        build: &crate::build::BuildRequest,
        required_features: &[&str],
    ) -> io::Result<crate::backend::BackendTarget> {
        if let Some(pool) = self.trivial_pool(build, required_features) {
            return pool
                .targets()
                .next()
                .cloned()
                .ok_or_else(|| io::Error::other("trivial local backend is unavailable"));
        }
        self.selected_target(build.system(), required_features)
    }

    fn selected_target(
        &self,
        system: &str,
        required_features: &[&str],
    ) -> io::Result<crate::backend::BackendTarget> {
        if tracing::enabled!(tracing::Level::DEBUG) {
            let mut supported = 0;
            let mut excluded_policy = 0;
            let mut excluded_ssh = 0;
            let mut incompatible = 0;
            for target in self.backends.inner.pool.targets() {
                if !self.ordinary_target(target) {
                    excluded_policy += 1;
                } else if !target.supports(system, required_features) {
                    incompatible += 1;
                } else if target.kind() == BackendKind::StaticSsh
                    && (!self
                        .backends
                        .inner
                        .schedulable_static_ssh
                        .read()
                        .unwrap_or_else(|p| p.into_inner())
                        .contains(target.name())
                        || !self
                            .backends
                            .inner
                            .static_ssh_health
                            .is_ready(target.name()))
                {
                    excluded_ssh += 1;
                } else {
                    supported += 1;
                }
            }
            tracing::debug!(
                event = "backend.routing.candidates",
                eligible_count = supported,
                policy_excluded_count = excluded_policy,
                incompatible_count = incompatible,
                ssh_unready_count = excluded_ssh,
                required_feature_count = required_features.len()
            );
        }
        let selected = self
            .backends
            .inner
            .pool
            .targets()
            .filter(|target| {
                self.ordinary_target(target)
                    && target.supports(system, required_features)
                    && (target.kind() != BackendKind::StaticSsh
                        || (self
                            .backends
                            .inner
                            .schedulable_static_ssh
                            .read()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .contains(target.name())
                            && self
                                .backends
                                .inner
                                .static_ssh_health
                                .is_ready(target.name())))
            })
            .fold(
                None::<&crate::backend::BackendTarget>,
                |selected, target| match selected {
                    Some(current)
                        if current.selection_priority() >= target.selection_priority() =>
                    {
                        selected
                    }
                    _ => Some(target),
                },
            )
            .cloned();
        match selected {
            Some(target) => {
                if target.kind() == BackendKind::Nomad {
                    let config = self
                        .backends
                        .inner
                        .nomad
                        .iter()
                        .find(|config| config.target().name() == target.name())
                        .ok_or_else(|| io::Error::other("selected backend is not configured"))?;
                    config
                        .select_resource_profile(required_features)
                        .map_err(|_| {
                            io::Error::new(
                                io::ErrorKind::InvalidInput,
                                "Nomad resource profile selection is ambiguous",
                            )
                        })?;
                }
                tracing::debug!(
                    event = "backend.routing.selected",
                    backend_name = target.name(),
                    backend_kind = target.kind().as_str(),
                    system,
                    required_feature_count = required_features.len(),
                    "build backend selected"
                );
                Ok(target)
            }
            None => {
                tracing::debug!(
                    event = "backend.routing.unavailable",
                    system,
                    required_feature_count = required_features.len(),
                    "no compatible build backend available"
                );
                Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "BuildDerivation execution is unavailable",
                ))
            }
        }
    }

    fn execute_with_logs(
        &mut self,
        execution: &BuildExecution<'_>,
        logs: &mut dyn FnMut(&[u8]) -> io::Result<()>,
        cancelled: &mut dyn FnMut() -> io::Result<bool>,
    ) -> io::Result<BuildResult> {
        let features = execution
            .build()
            .required_system_features()
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>();
        let permit = if let Some(pool) = self.trivial_pool(execution.build(), &features) {
            pool.acquire(
                execution.build().system(),
                &features,
                self.backends.inner.permit_wait,
            )?
        } else {
            let target_name = execution
                .target_name()
                .ok_or_else(|| io::Error::other("selected backend is unavailable"))?;
            if self.backends.inner.trivial_only_backend.as_deref() == Some(target_name) {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "backend is reserved for trivial builds",
                ));
            }
            self.backends
                .inner
                .pool
                .acquire_target(target_name, self.backends.inner.permit_wait)?
        };
        self.execute_reserved(execution, permit, logs, cancelled)
    }

    fn execute_reserved(
        &mut self,
        execution: &BuildExecution<'_>,
        permit: crate::backend::BackendPermit,
        logs: &mut dyn FnMut(&[u8]) -> io::Result<()>,
        cancelled: &mut dyn FnMut() -> io::Result<bool>,
    ) -> io::Result<BuildResult> {
        if !self.ordinary_target(permit.target()) {
            let features = execution
                .build()
                .required_system_features()
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>();
            let eligible = permit.is_trivial()
                && self
                    .trivial_pool(execution.build(), &features)
                    .is_some_and(|pool| pool.targets().any(|target| target == permit.target()));
            if !eligible {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "backend is reserved for trivial builds",
                ));
            }
        }
        self.database.wait_for_ownership()?;
        let target_name = permit.target().name().to_owned();
        let target_kind = permit.target().kind();
        let execution_span = tracing::info_span!(
            "backend.execution",
            backend_name = target_name,
            backend_kind = target_kind.as_str()
        );
        execution.trace_context().set_parent(&execution_span);
        let _execution_entered = execution_span.enter();
        let mut execution = execution.clone();
        execution.set_target_name(&target_name)?;
        let routed_trace_context = telchar_telemetry::TraceContext::capture_current();
        if routed_trace_context.trace_id().is_some() {
            execution.set_trace_context(routed_trace_context);
        }
        let execution = &execution;
        let started = std::time::Instant::now();
        let _trivial_metrics = if permit.is_trivial() {
            execution
                .build()
                .trivial_reason()
                .map(crate::service::metrics::TrivialLocalExecution::start)
        } else {
            None
        };
        tracing::debug!(
            event = "backend.execution.started",
            request_id = execution.request_id(),
            derivation_path = %String::from_utf8_lossy(execution.build().derivation_path()),
            backend_name = target_name,
            backend_kind = target_kind.as_str(),
            "backend execution started"
        );
        let mut backend: Box<dyn BuildBackend> = match target_kind {
            BackendKind::Local => match (
                &self.backends.inner.local_build_helper,
                &self.backends.inner.gateway_store,
            ) {
                (Some(helper), Some(endpoint)) => Box::new(
                    crate::backend::local::NixStoreExecutor::new(helper, endpoint.to_string())?,
                ),
                (None, Some(endpoint)) => Box::new(
                    crate::backend::local::GatewayStoreExecutor::new(endpoint.clone()),
                ),
                _ => Box::new(crate::backend::local::UnavailableBuildExecutor),
            },
            BackendKind::StaticSsh => {
                let config = self
                    .backends
                    .inner
                    .static_ssh
                    .iter()
                    .find(|config| config.target().name() == permit.target().name())
                    .ok_or_else(|| io::Error::other("selected backend is not configured"))?;
                let gateway_store =
                    self.backends.inner.gateway_store.as_ref().ok_or_else(|| {
                        io::Error::other("gateway store endpoint is not configured")
                    })?;
                Box::new(
                    crate::backend::static_ssh::StaticSshBackend::with_connections(
                        config.clone(),
                        gateway_store.clone(),
                        self.backends.inner.object_admission.clone(),
                        self.backends
                            .inner
                            .static_ssh_connections
                            .get(config.target().name())
                            .ok_or_else(|| {
                                io::Error::other("selected SSH connection pool is unavailable")
                            })?
                            .clone(),
                    )
                    .with_database(self.database.clone(), self.shared_builds.clone()),
                )
            }
            BackendKind::Nomad => {
                let config = self
                    .backends
                    .inner
                    .nomad
                    .iter()
                    .find(|config| config.target().name() == permit.target().name())
                    .ok_or_else(|| io::Error::other("selected backend is not configured"))?;
                let shared_build_key = execution.build().shared_build_key();
                let result = crate::nomad::backend::NomadClient::new(config.clone())?.execute(
                    &self.database,
                    execution,
                    shared_build_key.as_bytes(),
                    logs,
                    &self.shared_builds,
                    config.transfer_limits().live_log_queue_bytes(),
                    cancelled,
                );
                let liability = (|| {
                    let pending =
                        crate::persistence::read_nomad_execution_obligations(&self.database)
                            .map_err(|error| io::Error::other(error.to_string()))?;
                    let derivation = std::str::from_utf8(execution.build().derivation_path())
                        .map_err(|_| io::Error::other("Nomad derivation path is invalid"))?;
                    let attempt =
                        crate::persistence::read_shared_build_attempt(&self.database, derivation)
                            .map_err(|error| io::Error::other(error.to_string()))?;
                    Ok::<_, io::Error>(
                        attempt.filter(|attempt| {
                            pending.iter().any(|(id, _)| *id == attempt.attempt_id)
                        }),
                    )
                })();
                let liability = match liability {
                    Ok(attempt) => attempt,
                    Err(error) => {
                        tracing::debug!(event = "backend.permit.retained", request_id = execution.request_id(), backend_name = target_name, reason = "nomad-obligation-query-uncertain", error_kind = ?error.kind());
                        self.backends
                            .inner
                            .uncertain_nomad_permits
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .push(permit);
                        return Err(error);
                    }
                };
                if let Some(attempt) = liability {
                    tracing::debug!(
                        event = "backend.permit.retained",
                        request_id = execution.request_id(),
                        backend_name = target_name,
                        attempt_id = attempt.attempt_id,
                        reason = "nomad-execution-obligation-pending"
                    );
                    self.backends
                        .inner
                        .nomad_obligations
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .insert(attempt.attempt_id, permit);
                }
                let result_name = if result
                    .as_ref()
                    .is_ok_and(|result| result.failure().is_none())
                {
                    "succeeded"
                } else {
                    "failed"
                };
                let failure_class = result.as_ref().err().map(|error| match error.kind() {
                    io::ErrorKind::TimedOut => "timeout",
                    io::ErrorKind::Interrupted => "cancelled",
                    _ => "infrastructure",
                });
                crate::service::metrics::backend_execution_finished(
                    &target_name,
                    target_kind.as_str(),
                    started.elapsed(),
                    result_name,
                    failure_class,
                );
                tracing::debug!(
                        event = "backend.execution.completed",
                request_id = execution.request_id(),
                derivation_path = %String::from_utf8_lossy(execution.build().derivation_path()),
                        backend_name = target_name,
                        backend_kind = target_kind.as_str(),
                        result = result_name,
                        failure_class,
                        duration_ms = started.elapsed().as_millis(),
                        "backend execution completed"
                    );
                return result;
            }
        };
        let capture = std::str::from_utf8(execution.build().derivation_path())
            .ok()
            .and_then(|path| {
                crate::persistence::read_shared_build_attempt(&self.database, path)
                    .ok()
                    .flatten()
            })
            .and_then(|attempt| {
                self.shared_builds
                    .begin_attempt_logs(&self.database, attempt.attempt_id)
            });
        let result = backend.execute_with_logs(
            execution,
            &mut |chunk| {
                if let Some(capture) = &capture {
                    capture.push(chunk);
                }
                self.shared_builds
                    .publish_log(&execution.build().shared_build_key(), chunk);
                logs(chunk)
            },
            cancelled,
        );
        if result.is_ok()
            && let Some(capture) = capture
        {
            capture.finish();
        }
        let result_name = if result
            .as_ref()
            .is_ok_and(|result| result.failure().is_none())
        {
            "succeeded"
        } else {
            "failed"
        };
        let failure_class = result.as_ref().err().map(|error| match error.kind() {
            io::ErrorKind::TimedOut => "timeout",
            io::ErrorKind::Interrupted => "cancelled",
            _ => "infrastructure",
        });
        crate::service::metrics::backend_execution_finished(
            &target_name,
            target_kind.as_str(),
            started.elapsed(),
            result_name,
            failure_class,
        );
        tracing::debug!(
            event = "backend.execution.completed",
            request_id = execution.request_id(),
            derivation_path = %String::from_utf8_lossy(execution.build().derivation_path()),
            backend_name = target_name,
            backend_kind = target_kind.as_str(),
            result = result_name,
            failure_class,
            duration_ms = started.elapsed().as_millis(),
            "backend execution completed"
        );
        result
    }
}

fn request_placement_rank(
    target: &crate::backend::BackendTarget,
    request_backend_counts: &std::collections::BTreeMap<String, usize>,
    producer_bytes: u64,
) -> (usize, u64, u32) {
    (
        request_backend_counts
            .get(target.name())
            .copied()
            .unwrap_or(0),
        producer_bytes,
        target.selection_priority(),
    )
}

#[cfg(test)]
mod request_placement_tests {
    use super::*;
    use crate::backend::BackendTarget;

    #[test]
    fn completed_request_nodes_rank_before_bytes_and_configured_priority() {
        let colocated = BackendTarget::new(
            "colocated",
            BackendKind::Local,
            "x86_64-linux",
            [] as [&str; 0],
        )
        .unwrap();
        let producer = BackendTarget::new(
            "producer",
            BackendKind::Local,
            "x86_64-linux",
            [] as [&str; 0],
        )
        .unwrap()
        .with_selection_priority(100)
        .unwrap();
        let counts = std::collections::BTreeMap::from([
            ("colocated".to_owned(), 2),
            ("producer".to_owned(), 1),
        ]);
        assert!(
            request_placement_rank(&colocated, &counts, 0)
                > request_placement_rank(&producer, &counts, u64::MAX)
        );
        let equal_counts = std::collections::BTreeMap::from([
            ("colocated".to_owned(), 2),
            ("producer".to_owned(), 2),
        ]);
        assert!(
            request_placement_rank(&colocated, &equal_counts, 10)
                > request_placement_rank(&producer, &equal_counts, 1)
        );
    }
}

#[cfg(test)]
mod request_capacity_tests {
    use super::*;
    use crate::backend::{BackendPool, BackendTarget};
    use std::collections::BTreeMap;
    use std::time::Duration;

    #[test]
    fn request_colocation_spreads_only_when_preferred_compatible_capacity_is_full() {
        let pool = BackendPool::new(
            vec![
                BackendTarget::new("other-system", BackendKind::Local, "aarch64-linux", ["kvm"])
                    .unwrap(),
                BackendTarget::new("colocated", BackendKind::Local, "x86_64-linux", ["kvm"])
                    .unwrap(),
                BackendTarget::new("fallback", BackendKind::Local, "x86_64-linux", ["kvm"])
                    .unwrap()
                    .with_selection_priority(100)
                    .unwrap(),
            ],
            vec![1, 2, 1],
        )
        .unwrap();
        let counts = BTreeMap::from([
            ("other-system".to_owned(), 100),
            ("colocated".to_owned(), 2),
        ]);
        let acquire = || {
            pool.acquire_placement_where(
                "x86_64-linux",
                &["kvm"],
                Duration::from_millis(1),
                |_| true,
                |target| {
                    request_placement_rank(target, &counts, u64::from(target.name() == "fallback"))
                },
            )
            .unwrap()
        };
        let first = acquire();
        let second = acquire();
        let third = acquire();
        assert_eq!(first.target().name(), "colocated");
        assert_eq!(second.target().name(), "colocated");
        assert_eq!(third.target().name(), "fallback");
        drop(first);
        let resumed = acquire();
        assert_eq!(resumed.target().name(), "colocated");
    }
}

#[cfg(test)]
mod request_reservation_tests {
    use super::*;
    use crate::backend::BackendTarget;
    use std::collections::BTreeMap;

    #[test]
    fn configured_reservation_uses_request_counts_then_bytes_and_defaults_to_config_priority() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("service.toml");
        std::fs::write(&path, "route_trivial_local = false\n[backends.local]\nname = \"configured\"\nsystem = \"x86_64-linux\"\nmaximum_concurrent_builds = 1\n").unwrap();
        let config = ServiceConfig::load_from_default(&path).unwrap();
        let mut backends = ConfiguredBackends::new(&config, None).unwrap();
        Arc::get_mut(&mut backends.inner).unwrap().pool = BackendPool::new(
            vec![
                BackendTarget::new(
                    "configured",
                    BackendKind::Local,
                    "x86_64-linux",
                    [] as [&str; 0],
                )
                .unwrap()
                .with_selection_priority(100)
                .unwrap(),
                BackendTarget::new(
                    "colocated",
                    BackendKind::Local,
                    "x86_64-linux",
                    [] as [&str; 0],
                )
                .unwrap(),
            ],
            vec![1, 1],
        )
        .unwrap();
        let executor = BackendExecutor {
            backends,
            database: crate::persistence::Database::connect("postgresql://127.0.0.1:1/unused")
                .unwrap(),
            shared_builds: Arc::new(crate::shared_build::SharedBuildRegistry::new()),
        };
        let counts = BTreeMap::from([("colocated".to_owned(), 2)]);
        let colocated = executor
            .reserve_with_producers("x86_64-linux", &[], &[], &counts)
            .unwrap()
            .unwrap();
        assert_eq!(colocated.target().name(), "colocated");
        let spread = executor
            .reserve_with_producers("x86_64-linux", &[], &[], &counts)
            .unwrap()
            .unwrap();
        assert_eq!(spread.target().name(), "configured");
        drop((colocated, spread));
        let default = executor
            .reserve_with_producers("x86_64-linux", &[], &[], &BTreeMap::new())
            .unwrap()
            .unwrap();
        assert_eq!(default.target().name(), "configured");
        drop(default);
        let equal_counts =
            BTreeMap::from([("colocated".to_owned(), 2), ("configured".to_owned(), 2)]);
        let producers = [crate::persistence::OutputProducer {
            backend_name: "colocated".to_owned(),
            backend_kind: BackendKind::Local,
            location: None,
            nar_size: 100,
        }];
        let colocated = executor
            .reserve_with_producers("x86_64-linux", &[], &producers, &equal_counts)
            .unwrap()
            .unwrap();
        assert_eq!(colocated.target().name(), "colocated");
        drop(colocated);
        let configured = executor
            .reserve_with_producers("x86_64-linux", &[], &producers, &BTreeMap::new())
            .unwrap()
            .unwrap();
        assert_eq!(configured.target().name(), "configured");
    }
}

#[cfg(test)]
mod trivial_local_tests {
    use super::*;
    use crate::build::BuildRequest;
    use std::time::Duration;

    fn configured(enabled: bool) -> (ServiceConfig, ConfiguredBackends) {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("service.toml");
        std::fs::write(&path, format!("route_trivial_local = {enabled}\nlocal_trivial_backend = 'gateway'\nlocal_trivial_slots = 2\n[backends.local]\nname = 'gateway'\nsystem = 'x86_64-linux'\nmaximum_concurrent_builds = 1\n")).unwrap();
        let config = ServiceConfig::load_from_default(&path).unwrap();
        let mut backends = ConfiguredBackends::new(&config, None).unwrap();
        let inner = Arc::get_mut(&mut backends.inner).unwrap();
        inner.permit_wait = Duration::from_millis(1);
        inner.pool = BackendPool::new(
            vec![
                config.local_backend().unwrap().target().clone(),
                crate::backend::BackendTarget::new(
                    "remote",
                    BackendKind::Nomad,
                    "x86_64-linux",
                    ["kvm"],
                )
                .unwrap()
                .with_selection_priority(100)
                .unwrap(),
                crate::backend::BackendTarget::new(
                    "arm",
                    BackendKind::Nomad,
                    "aarch64-linux",
                    [] as [&str; 0],
                )
                .unwrap(),
            ],
            vec![1, 4, 1],
        )
        .unwrap();
        (config, backends)
    }

    fn executor(backends: ConfiguredBackends) -> BackendExecutor {
        backends
            .executor(
                crate::persistence::Database::connect("postgresql://127.0.0.1:1/unused").unwrap(),
                Arc::new(crate::shared_build::SharedBuildRegistry::new()),
            )
            .unwrap()
    }

    fn build(
        backends: &ConfiguredBackends,
        system: &str,
        trivial: bool,
        features: &str,
    ) -> BuildRequest {
        let contents = format!(
            "Derive([(\"out\",\"/nix/store/11111111111111111111111111111111-trivial\",\"\",\"\")],[],[],\"{system}\",\"/bin/sh\",[],[(\"out\",\"/nix/store/11111111111111111111111111111111-trivial\"),(\"preferLocalBuild\",\"{}\"),(\"requiredSystemFeatures\",\"{features}\")])",
            u8::from(trivial)
        );
        BuildRequest::from_stored_derivation(
            b"/nix/store/00000000000000000000000000000000-trivial.drv",
            contents.as_bytes(),
            &backends.targets().cloned().collect::<Vec<_>>(),
        )
        .unwrap()
    }

    #[test]
    fn trivial_provisional_selection_uses_local_before_remote_profile_validation() {
        let (_, backends) = configured(true);
        let build = build(&backends, "x86_64-linux", true, "");
        let executor = executor(backends);
        assert_eq!(
            executor.selected_build_target(&build, &[]).unwrap().name(),
            "gateway"
        );
    }

    fn trivial_only_configured() -> (ServiceConfig, ConfiguredBackends) {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("service.toml");
        std::fs::write(&path, "local_trivial_backend = 'gateway'\n[backends.local]\nname = 'gateway'\nsystem = 'x86_64-linux'\nmaximum_concurrent_builds = 1\ntrivial_only = true\n").unwrap();
        let config = ServiceConfig::load_from_default(&path).unwrap();
        let mut backends = ConfiguredBackends::new(&config, None).unwrap();
        Arc::get_mut(&mut backends.inner).unwrap().permit_wait = Duration::from_millis(1);
        (config, backends)
    }

    #[test]
    fn default_and_explicit_false_keep_ordinary_local_capacity() {
        for enabled in [true, false] {
            for option in ["", "trivial_only = false\n"] {
                let root = tempfile::tempdir().unwrap();
                let path = root.path().join("service.toml");
                std::fs::write(&path, format!("route_trivial_local = {enabled}\nlocal_trivial_backend = 'gateway'\n[backends.local]\nname = 'gateway'\nsystem = 'x86_64-linux'\nmaximum_concurrent_builds = 1\n{option}")).unwrap();
                let config = ServiceConfig::load_from_default(&path).unwrap();
                let backends = ConfiguredBackends::new(&config, None).unwrap();
                let ordinary = build(&backends, "x86_64-linux", false, "");
                let executor = executor(backends);
                assert_eq!(
                    executor
                        .selected_build_target(&ordinary, &[])
                        .unwrap()
                        .name(),
                    "gateway"
                );
                let execution =
                    BuildExecution::new("request", &ordinary, Duration::from_secs(1)).unwrap();
                let permit = executor.reserve_build(&execution, &[]).unwrap().unwrap();
                assert_eq!(permit.target().name(), "gateway");
                assert!(!permit.is_trivial());
            }
        }
    }

    #[test]
    fn trivial_only_local_retains_admission_recovery_and_dedicated_capacity() {
        use crate::shared_build::recovery::RecoveryBackend;
        let (_, backends) = trivial_only_configured();
        assert_eq!(backends.targets().count(), 1);
        assert_eq!(
            backends.capabilities("gateway"),
            Some((BackendKind::Local, BackendKind::Local.capabilities()))
        );
        let ordinary = build(&backends, "x86_64-linux", false, "");
        assert!(ordinary.trivial_reason().is_none());
        let trivial = build(&backends, "x86_64-linux", true, "");
        assert!(trivial.trivial_reason().is_some());
        let incompatible = build(&configured(true).1, "x86_64-linux", true, "kvm");
        let mut executor = executor(backends);
        assert_eq!(
            executor.compatible_live_log_queue_bytes("x86_64-linux", &[]),
            64 * 1024
        );
        for request in [&ordinary, &incompatible] {
            let features = request
                .required_system_features()
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>();
            assert_eq!(
                executor
                    .selected_build_target(request, &features)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::Unsupported
            );
            let mut execution =
                BuildExecution::new("request", request, Duration::from_secs(1)).unwrap();
            execution.set_target_name("gateway").unwrap();
            assert_eq!(
                executor
                    .reserve_build(&execution, &features)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::Unsupported
            );
            assert_eq!(
                executor.execute(&execution).unwrap_err().kind(),
                io::ErrorKind::Unsupported
            );
        }
        assert!(executor.selected_target("x86_64-linux", &[]).is_err());
        assert_eq!(
            executor
                .reserve_target("x86_64-linux", &[])
                .unwrap_err()
                .kind(),
            io::ErrorKind::Unsupported
        );
        assert!(executor.selected_target("aarch64-linux", &[]).is_err());
        let execution = BuildExecution::new("gateway", &trivial, Duration::from_secs(1)).unwrap();
        assert_eq!(
            executor
                .selected_build_target(&trivial, &[])
                .unwrap()
                .name(),
            "gateway"
        );
        let permit = executor.reserve_build(&execution, &[]).unwrap().unwrap();
        assert_eq!(permit.target().name(), "gateway");
        assert!(permit.is_trivial());
    }

    #[test]
    fn autoscaling_capacity_tracks_independent_trivial_occupancy_and_strict_exclusion() {
        for strict in [false, true] {
            let (config, backends) = if strict {
                trivial_only_configured()
            } else {
                configured(true)
            };
            let trivial = build(&backends, "x86_64-linux", true, "");
            let executor = executor(backends.clone());
            let execution =
                BuildExecution::new("trivial", &trivial, Duration::from_secs(1)).unwrap();
            let permit = executor.reserve_build(&execution, &[]).unwrap().unwrap();
            let snapshot = backends.capacity_snapshot();
            let local = snapshot
                .iter()
                .filter(|(target, _, _, _, _)| target.name() == "gateway")
                .collect::<Vec<_>>();
            assert_eq!(local.len(), if strict { 1 } else { 2 });
            let dedicated = local.iter().find(|entry| entry.4 == "trivial").unwrap();
            assert_eq!(dedicated.2, 1);
            if !strict {
                assert_eq!(
                    local.iter().find(|entry| entry.4 == "ordinary").unwrap().2,
                    0
                );
            }
            let replacement = ConfiguredBackends::new(&config, None)
                .unwrap()
                .retain_runtime_state(&config, &backends)
                .unwrap();
            assert_eq!(
                replacement
                    .capacity_snapshot()
                    .iter()
                    .find(|entry| entry.4 == "trivial")
                    .unwrap()
                    .2,
                1
            );
            drop(permit);
            assert_eq!(
                replacement
                    .capacity_snapshot()
                    .iter()
                    .find(|entry| entry.4 == "trivial")
                    .unwrap()
                    .2,
                0
            );
        }
    }

    #[test]
    fn trivial_only_reserved_execution_rejects_reused_or_ordinary_permits() {
        let (_, backends) = trivial_only_configured();
        let trivial = build(&backends, "x86_64-linux", true, "");
        let ordinary = build(&backends, "x86_64-linux", false, "");
        let incompatible = build(&configured(true).1, "x86_64-linux", true, "kvm");
        let mut executor = executor(backends.clone());
        let trivial_execution =
            BuildExecution::new("trivial", &trivial, Duration::from_secs(1)).unwrap();
        for request in [&ordinary, &incompatible] {
            let permit = executor
                .reserve_build(&trivial_execution, &[])
                .unwrap()
                .unwrap();
            let execution =
                BuildExecution::new("request", request, Duration::from_secs(1)).unwrap();
            let error = executor
                .execute_reserved(&execution, permit, &mut |_| Ok(()), &mut || Ok(false))
                .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::Unsupported);
            assert_eq!(error.to_string(), "backend is reserved for trivial builds");
        }
        let pool = BackendPool::new(backends.targets().cloned().collect(), vec![1]).unwrap();
        let permit = pool
            .acquire_target("gateway", Duration::from_millis(1))
            .unwrap();
        assert!(!permit.is_trivial());
        let error = executor
            .execute_reserved(&trivial_execution, permit, &mut |_| Ok(()), &mut || {
                Ok(false)
            })
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        assert_eq!(error.to_string(), "backend is reserved for trivial builds");
    }

    #[test]
    fn trivial_only_local_never_fills_in_for_busy_or_unready_remote() {
        let (config, mut backends) = trivial_only_configured();
        let remote = crate::backend::BackendTarget::new(
            "remote",
            BackendKind::StaticSsh,
            "x86_64-linux",
            ["kvm"],
        )
        .unwrap();
        let inner = Arc::get_mut(&mut backends.inner).unwrap();
        inner.pool = BackendPool::new(
            vec![config.local_backend().unwrap().target().clone(), remote],
            vec![1, 1],
        )
        .unwrap();
        inner.static_ssh_health = crate::backend::static_ssh::StaticSshHealth::from_states(
            &[],
            [(
                "remote",
                crate::backend::static_ssh::StaticSshHealthState::Ready,
            )],
        );
        inner
            .schedulable_static_ssh
            .write()
            .unwrap()
            .insert("remote".to_owned());
        let ordinary = build(&backends, "x86_64-linux", false, "");
        let trivial = build(&backends, "x86_64-linux", true, "");
        let incompatible = build(&backends, "x86_64-linux", true, "kvm");
        let arm = build(&configured(true).1, "aarch64-linux", true, "");
        let executor = executor(backends.clone());
        assert_eq!(
            executor
                .selected_build_target(&ordinary, &[])
                .unwrap()
                .name(),
            "remote"
        );
        assert_eq!(
            executor
                .selected_build_target(&incompatible, &["kvm"])
                .unwrap()
                .name(),
            "remote"
        );
        assert!(executor.selected_build_target(&arm, &[]).is_err());
        let held = executor
            .reserve_target("x86_64-linux", &[])
            .unwrap()
            .unwrap();
        assert_eq!(held.target().name(), "remote");
        assert_eq!(
            executor
                .reserve_target("x86_64-linux", &[])
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );
        let mut ordinary_execution =
            BuildExecution::new("ordinary", &ordinary, Duration::from_secs(1)).unwrap();
        ordinary_execution.set_request_backend_counts(std::collections::BTreeMap::from([(
            "gateway".to_owned(),
            10,
        )]));
        assert_eq!(
            executor
                .reserve_build(&ordinary_execution, &[])
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );
        let execution = BuildExecution::new("gateway", &trivial, Duration::from_secs(1)).unwrap();
        assert!(
            executor
                .reserve_build(&execution, &[])
                .unwrap()
                .unwrap()
                .is_trivial()
        );
        drop(held);
        backends.static_ssh_scheduling().write().unwrap().clear();
        assert!(executor.selected_target("x86_64-linux", &[]).is_err());
        assert_eq!(
            executor
                .reserve_target("x86_64-linux", &[])
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotConnected
        );
    }

    #[test]
    fn trivial_pins_despite_remote_priority_locality_and_full_normal_capacity() {
        let (_, backends) = configured(true);
        let build = build(&backends, "x86_64-linux", true, "");
        let ordinary = backends
            .inner
            .pool
            .acquire_target("gateway", Duration::from_millis(1))
            .unwrap();
        let executor = executor(backends);
        let mut execution = BuildExecution::new("trivial", &build, Duration::from_secs(1)).unwrap();
        execution.set_request_backend_counts(std::collections::BTreeMap::from([(
            "remote".to_owned(),
            10,
        )]));
        execution.set_producers(vec![crate::persistence::OutputProducer {
            backend_name: "remote".to_owned(),
            backend_kind: BackendKind::Nomad,
            location: None,
            nar_size: u64::MAX,
        }]);
        let first = executor.reserve_build(&execution, &[]).unwrap().unwrap();
        let second = executor.reserve_build(&execution, &[]).unwrap().unwrap();
        assert_eq!(first.target().name(), "gateway");
        assert_eq!(second.target().name(), "gateway");
        assert_eq!(
            executor.reserve_build(&execution, &[]).unwrap_err().kind(),
            io::ErrorKind::TimedOut,
            "must not spill onto remote when dedicated slots are full"
        );
        drop(first);
        let resumed = executor.reserve_build(&execution, &[]).unwrap().unwrap();
        assert_eq!(resumed.target().name(), "gateway");
        drop((ordinary, second, resumed));
    }

    #[test]
    fn trivial_slots_do_not_consume_normal_slots_and_survive_reload() {
        let (config, backends) = configured(true);
        let build = build(&backends, "x86_64-linux", true, "");
        let execution = BuildExecution::new("trivial", &build, Duration::from_secs(1)).unwrap();
        let first = executor(backends.clone())
            .reserve_build(&execution, &[])
            .unwrap()
            .unwrap();
        let second = executor(backends.clone())
            .reserve_build(&execution, &[])
            .unwrap()
            .unwrap();
        let ordinary = backends
            .inner
            .pool
            .acquire_target("gateway", Duration::from_millis(1))
            .unwrap();
        let mut reloaded = ConfiguredBackends::new(&config, None)
            .unwrap()
            .retain_runtime_state(&config, &backends)
            .unwrap();
        Arc::get_mut(&mut reloaded.inner).unwrap().permit_wait = Duration::from_millis(1);
        let reloaded = executor(reloaded);
        assert_eq!(
            reloaded.reserve_build(&execution, &[]).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        drop(first);
        assert_eq!(
            reloaded
                .reserve_build(&execution, &[])
                .unwrap()
                .unwrap()
                .target()
                .name(),
            "gateway"
        );
        drop((second, ordinary));
    }

    #[test]
    fn public_execute_path_waits_for_dedicated_capacity_without_remote_spillover() {
        let (_, backends) = configured(true);
        let build = build(&backends, "x86_64-linux", true, "");
        let mut execution = BuildExecution::new("trivial", &build, Duration::from_secs(1)).unwrap();
        execution.set_target_name("remote").unwrap();
        let mut executor = executor(backends);
        let first = executor.reserve_build(&execution, &[]).unwrap().unwrap();
        let second = executor.reserve_build(&execution, &[]).unwrap().unwrap();
        let error = executor
            .execute_with_logs(&execution, &mut |_| Ok(()), &mut || Ok(false))
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        drop((first, second));
    }

    #[test]
    fn disabled_public_execute_path_preserves_the_exact_selected_target() {
        let (_, backends) = configured(false);
        let build = build(&backends, "x86_64-linux", true, "");
        let mut execution =
            BuildExecution::new("ordinary", &build, Duration::from_secs(1)).unwrap();
        execution.set_target_name("gateway").unwrap();
        let held = backends
            .inner
            .pool
            .acquire_target("gateway", Duration::from_millis(1))
            .unwrap();
        let error = executor(backends)
            .execute_with_logs(&execution, &mut |_| Ok(()), &mut || Ok(false))
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        drop(held);
    }

    #[test]
    fn admitted_builtin_fetch_uses_dedicated_local_capacity() {
        let (_, backends) = configured(true);
        let contents = br#"Derive([("out","/nix/store/11111111111111111111111111111111-trivial","sha256","0000000000000000000000000000000000000000000000000000000000000000")],[],[],"builtin","builtin:fetchurl",[],[("out","/nix/store/11111111111111111111111111111111-trivial")])"#;
        let build = BuildRequest::from_stored_derivation(
            b"/nix/store/00000000000000000000000000000000-trivial.drv",
            contents,
            &backends.targets().cloned().collect::<Vec<_>>(),
        )
        .unwrap();
        let execution = BuildExecution::new("builtin", &build, Duration::from_secs(1)).unwrap();
        let permit = executor(backends)
            .reserve_build(&execution, &[])
            .unwrap()
            .unwrap();
        assert_eq!(permit.target().name(), "gateway");
        assert!(permit.is_trivial());
    }

    #[test]
    fn nontrivial_incompatible_and_disabled_requests_keep_ordinary_routing() {
        for (enabled, system, trivial, features, expected) in [
            (true, "x86_64-linux", false, "", "remote"),
            (true, "aarch64-linux", true, "", "arm"),
            (true, "x86_64-linux", true, "kvm", "remote"),
            (false, "x86_64-linux", true, "", "remote"),
        ] {
            let (_, backends) = configured(enabled);
            let build = build(&backends, system, trivial, features);
            let execution =
                BuildExecution::new("fallback", &build, Duration::from_secs(1)).unwrap();
            let permit = executor(backends)
                .reserve_build(
                    &execution,
                    &if features.is_empty() {
                        vec![]
                    } else {
                        vec![features]
                    },
                )
                .unwrap()
                .unwrap();
            assert_eq!(permit.target().name(), expected);
        }
    }
}

#[cfg(test)]
mod producer_eligibility_tests {
    use super::*;
    use crate::backend::static_ssh::{StaticSshHealth, StaticSshHealthState};

    #[test]
    fn queued_hint_observes_health_inventory_and_published_generations() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("service.toml");
        use std::os::unix::fs::PermissionsExt;
        let identity = root.path().join("identity");
        let hosts = root.path().join("known_hosts");
        let ssh = root.path().join("ssh");
        std::fs::write(&ssh, "#!/bin/sh\nexit 255\n").unwrap();
        std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(&identity, "fixture-key").unwrap();
        std::fs::set_permissions(&identity, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::write(&hosts, "builder.invalid ssh-ed25519 AAAA\n").unwrap();
        std::fs::write(
            &path,
            format!(
                r#"route_trivial_local = false
[[backends.ssh]]
system = "x86_64-linux"
maximum_concurrent_builds = 1
identity_file = {identity:?}
known_hosts_file = {hosts:?}
ssh_program = {ssh:?}
[backends.local]
name = "local"
system = "x86_64-linux"
maximum_concurrent_builds = 1
[backends.ssh.pool]
source = "static"
[backends.ssh.pool.builder]
address = "builder.invalid"
"#
            ),
        )
        .unwrap();
        let config = ServiceConfig::load_with_environment(&path, |_| None).unwrap();
        let name = config.static_ssh_backends()[0].target().name();
        let health = StaticSshHealth::from_states(
            config.static_ssh_backends(),
            [(name, StaticSshHealthState::Ready)],
        );
        let backends =
            ConfiguredBackends::with_health(&config, None, None, health.clone()).unwrap();
        let queued = Arc::clone(&backends.inner.producer_eligibility);
        let producer = crate::persistence::OutputProducer {
            backend_name: name.to_owned(),
            backend_kind: BackendKind::StaticSsh,
            location: None,
            nar_size: 1,
        };
        let available = || {
            queued.read().unwrap().available(
                "x86_64-linux",
                &[],
                false,
                std::slice::from_ref(&producer),
            )
        };
        assert!(available());
        assert!(!queued.read().unwrap().available(
            "aarch64-linux",
            &[],
            false,
            std::slice::from_ref(&producer)
        ));
        assert!(!queued.read().unwrap().available(
            "x86_64-linux",
            &["missing".into()],
            false,
            std::slice::from_ref(&producer)
        ));
        health.check_due_with(
            &mut |_| StaticSshHealthState::Unavailable,
            std::time::Instant::now(),
        );
        assert!(!available());
        // Reload swaps health handles; a queued closure must not keep the stopped generation.
        let ready = StaticSshHealth::from_states(
            config.static_ssh_backends(),
            [(name, StaticSshHealthState::Ready)],
        );
        let replacement = ConfiguredBackends::with_health(&config, None, None, ready)
            .unwrap()
            .retain_runtime_state(&config, &backends)
            .unwrap();
        let reloadable = ReloadableBackends::new(backends);
        reloadable.replace(replacement);
        assert!(available());
        reloadable.disable_static_ssh_not_in(&BTreeSet::new());
        assert!(!available());
        let replacement =
            ConfiguredBackends::with_static_ssh_inventory(&config, vec![], None, None)
                .unwrap()
                .retain_runtime_state(&config, &reloadable.snapshot())
                .unwrap();
        reloadable.replace(replacement);
        assert!(!available());
    }
}
