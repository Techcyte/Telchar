use super::*;

pub(super) struct NodeResources {
    pub gateway_store: crate::store::runtime::GatewayStoreRuntime,
    pub backends: crate::backend::routing::ConfiguredBackends,
    pub shared_builds: std::sync::Arc<crate::shared_build::SharedBuildRegistry>,
}

pub struct SessionBuilder<'a> {
    input: std::os::unix::net::UnixStream,
    output: std::os::unix::net::UnixStream,
    limits: ProtocolSessionLimits,
    backend_targets: Option<&'a [crate::backend::BackendTarget]>,
    running_disconnect_policy: Option<crate::service::deployment::RunningDisconnectPolicy>,
    output_retention: Option<crate::service::deployment::OutputRetention>,
    output_hook: Option<&'a crate::service::output_hook::OutputHook>,
    retain_original_derivations: bool,
    output_substitution: crate::service::config::OutputSubstitution,
    publication_policy: crate::service::hook_delivery::PublicationPolicy,
    maximum_retained_input_bytes: Option<u64>,
    stored_build_limits: Option<crate::build::StoredBuildLimits>,
    direct_store_keep_going: bool,
    direct_store_continue_after_failure: bool,
    direct_store_speculative_dependents: bool,
    direct_store_max_concurrent_nodes: usize,
    node_resources: Option<NodeResources>,
    store_query: Option<&'a mut dyn QueryValidPathsStore>,
    build_executor: Option<&'a mut dyn BuildBackend>,
    store_export: Option<&'a mut dyn crate::store::export::StoreExportBackend>,
    store_import: Option<&'a mut dyn crate::store::import::StoreImportBackend>,
    store_closure: Option<&'a mut dyn crate::store::closure::StoreClosureBackend>,
    store_retention: Option<&'a mut dyn crate::store::retention::StoreRetentionBackend>,
    store_substitution: Option<&'a mut dyn crate::store::substitution::StoreSubstitutionBackend>,
    database: Option<&'a crate::persistence::Database>,
    session_id: Option<&'a str>,
    audit_subject: Option<&'a str>,
    quota_subject: Option<&'a str>,
    audit: Option<&'a crate::service::audit::SessionAudit<'a>>,
    transfer_limits: Option<&'a crate::service::transfer_limits::TransferLimits>,
    object_admission: Option<&'a crate::service::transfer_limits::ObjectAdmissionState>,
    rate_admission: Option<&'a crate::service::transfer_limits::RateAdmissionState>,
    disk_reserve: Option<crate::service::disk_reserve::DiskReserve>,
    disk_probe: Option<&'a dyn crate::service::disk_reserve::DiskReserveProbe>,
    shared_builds: Option<&'a crate::shared_build::SharedBuildRegistry>,
    shared_build_scheduler: Option<&'a crate::shared_build::scheduler::SharedBuildScheduler>,
    scheduling_limits: Option<crate::service::config::SchedulingLimits>,
}

pub(super) struct SessionContext<'a> {
    pub input: std::os::unix::net::UnixStream,
    pub output: std::os::unix::net::UnixStream,
    pub limits: ProtocolSessionLimits,
    pub backend_targets: &'a [crate::backend::BackendTarget],
    pub running_disconnect_policy: crate::service::deployment::RunningDisconnectPolicy,
    pub output_retention: crate::service::deployment::OutputRetention,
    pub output_hook: Option<&'a crate::service::output_hook::OutputHook>,
    pub retain_original_derivations: bool,
    pub output_substitution: crate::service::config::OutputSubstitution,
    pub publication_policy: crate::service::hook_delivery::PublicationPolicy,
    pub maximum_retained_input_bytes: u64,
    pub stored_build_limits: crate::build::StoredBuildLimits,
    pub direct_store_keep_going: bool,
    pub direct_store_continue_after_failure: bool,
    pub direct_store_speculative_dependents: bool,
    pub direct_store_max_concurrent_nodes: usize,
    pub node_resources: NodeResources,
    pub store_query: &'a mut dyn QueryValidPathsStore,
    pub build_executor: &'a mut dyn BuildBackend,
    pub store_export: &'a mut dyn crate::store::export::StoreExportBackend,
    pub store_import: &'a mut dyn crate::store::import::StoreImportBackend,
    pub store_closure: &'a mut dyn crate::store::closure::StoreClosureBackend,
    pub store_retention: &'a mut dyn crate::store::retention::StoreRetentionBackend,
    pub store_substitution: &'a mut dyn crate::store::substitution::StoreSubstitutionBackend,
    pub database: &'a crate::persistence::Database,
    pub session_id: &'a str,
    pub audit_subject: &'a str,
    pub quota_subject: &'a str,
    pub audit: Option<&'a crate::service::audit::SessionAudit<'a>>,
    pub transfer_limits: &'a crate::service::transfer_limits::TransferLimits,
    pub object_admission: &'a crate::service::transfer_limits::ObjectAdmissionState,
    pub rate_admission: &'a crate::service::transfer_limits::RateAdmissionState,
    pub disk_reserve: crate::service::disk_reserve::DiskReserve,
    pub disk_probe: &'a dyn crate::service::disk_reserve::DiskReserveProbe,
    pub shared_builds: &'a crate::shared_build::SharedBuildRegistry,
    pub shared_build_scheduler: &'a crate::shared_build::scheduler::SharedBuildScheduler,
    pub scheduling_limits: crate::service::config::SchedulingLimits,
}

impl<'a> SessionBuilder<'a> {
    pub fn new(
        input: std::os::unix::net::UnixStream,
        output: std::os::unix::net::UnixStream,
        limits: ProtocolSessionLimits,
    ) -> Self {
        Self {
            input,
            output,
            limits,
            backend_targets: None,
            running_disconnect_policy: None,
            output_retention: None,
            output_hook: None,
            retain_original_derivations: true,
            output_substitution: Default::default(),
            publication_policy: Default::default(),
            maximum_retained_input_bytes: None,
            stored_build_limits: None,
            direct_store_keep_going: false,
            direct_store_continue_after_failure: true,
            direct_store_speculative_dependents: true,
            direct_store_max_concurrent_nodes: 8,
            node_resources: None,
            store_query: None,
            build_executor: None,
            store_export: None,
            store_import: None,
            store_closure: None,
            store_retention: None,
            store_substitution: None,
            database: None,
            session_id: None,
            audit_subject: None,
            quota_subject: None,
            audit: None,
            transfer_limits: None,
            object_admission: None,
            rate_admission: None,
            disk_reserve: None,
            disk_probe: None,
            shared_builds: None,
            shared_build_scheduler: None,
            scheduling_limits: None,
        }
    }

    pub fn direct_store_execution(
        mut self,
        maximum_nodes: usize,
        gateway_store: crate::store::runtime::GatewayStoreRuntime,
        backends: crate::backend::routing::ConfiguredBackends,
        shared_builds: std::sync::Arc<crate::shared_build::SharedBuildRegistry>,
    ) -> Self {
        self.direct_store_max_concurrent_nodes = maximum_nodes;
        self.node_resources = Some(NodeResources {
            gateway_store,
            backends,
            shared_builds,
        });
        self
    }

    pub fn output_hook(
        mut self,
        hook: Option<&'a crate::service::output_hook::OutputHook>,
    ) -> Self {
        self.output_hook = hook;
        self
    }

    pub fn retain_original_derivations(mut self, enabled: bool) -> Self {
        self.retain_original_derivations = enabled;
        self
    }

    pub fn output_substitution(
        mut self,
        value: crate::service::config::OutputSubstitution,
    ) -> Self {
        self.output_substitution = value;
        self
    }

    pub fn publication_policy(
        mut self,
        value: crate::service::hook_delivery::PublicationPolicy,
    ) -> Self {
        self.publication_policy = value;
        self
    }

    pub fn speculative_dependents(mut self, enabled: bool) -> Self {
        self.direct_store_speculative_dependents = enabled;
        self
    }

    pub fn stored_build_limits(mut self, value: crate::build::StoredBuildLimits) -> Self {
        self.stored_build_limits = Some(value);
        self
    }

    pub fn direct_store_policy(mut self, keep_going: bool, continue_after_failure: bool) -> Self {
        self.direct_store_keep_going = keep_going;
        self.direct_store_continue_after_failure = continue_after_failure;
        self
    }

    pub fn backend_targets(mut self, value: &'a [crate::backend::BackendTarget]) -> Self {
        self.backend_targets = Some(value);
        self
    }
    pub fn disconnect_policy(
        mut self,
        value: crate::service::deployment::RunningDisconnectPolicy,
    ) -> Self {
        self.running_disconnect_policy = Some(value);
        self
    }
    pub fn retention(
        mut self,
        value: crate::service::deployment::OutputRetention,
        maximum_input_bytes: u64,
    ) -> Self {
        self.output_retention = Some(value);
        self.maximum_retained_input_bytes = Some(maximum_input_bytes);
        self
    }
    pub fn stores(
        mut self,
        query: &'a mut dyn QueryValidPathsStore,
        export: &'a mut dyn crate::store::export::StoreExportBackend,
        import: &'a mut dyn crate::store::import::StoreImportBackend,
        closure: &'a mut dyn crate::store::closure::StoreClosureBackend,
        retention: &'a mut dyn crate::store::retention::StoreRetentionBackend,
        substitution: &'a mut dyn crate::store::substitution::StoreSubstitutionBackend,
    ) -> Self {
        self.store_query = Some(query);
        self.store_export = Some(export);
        self.store_import = Some(import);
        self.store_closure = Some(closure);
        self.store_retention = Some(retention);
        self.store_substitution = Some(substitution);
        self
    }
    pub fn build_executor(mut self, value: &'a mut dyn BuildBackend) -> Self {
        self.build_executor = Some(value);
        self
    }
    pub fn identity(
        mut self,
        database: &'a crate::persistence::Database,
        session_id: &'a str,
        audit_subject: &'a str,
        quota_subject: &'a str,
    ) -> Self {
        self.database = Some(database);
        self.session_id = Some(session_id);
        self.audit_subject = Some(audit_subject);
        self.quota_subject = Some(quota_subject);
        self
    }
    pub fn audit(mut self, audit: Option<&'a crate::service::audit::SessionAudit<'a>>) -> Self {
        self.audit = audit;
        self
    }
    pub fn transfer_admission(
        mut self,
        limits: &'a crate::service::transfer_limits::TransferLimits,
        objects: &'a crate::service::transfer_limits::ObjectAdmissionState,
        rate: &'a crate::service::transfer_limits::RateAdmissionState,
    ) -> Self {
        self.transfer_limits = Some(limits);
        self.object_admission = Some(objects);
        self.rate_admission = Some(rate);
        self
    }
    pub fn disk_admission(
        mut self,
        reserve: crate::service::disk_reserve::DiskReserve,
        probe: &'a dyn crate::service::disk_reserve::DiskReserveProbe,
    ) -> Self {
        self.disk_reserve = Some(reserve);
        self.disk_probe = Some(probe);
        self
    }

    pub fn shared_builds(
        mut self,
        registry: &'a crate::shared_build::SharedBuildRegistry,
        scheduler: &'a crate::shared_build::scheduler::SharedBuildScheduler,
        limits: crate::service::config::SchedulingLimits,
    ) -> Self {
        self.shared_builds = Some(registry);
        self.shared_build_scheduler = Some(scheduler);
        self.scheduling_limits = Some(limits);
        self
    }

    pub fn run(self) -> io::Result<()> {
        run_worker_session(self.build()?)
    }

    fn build(self) -> io::Result<SessionContext<'a>> {
        if self.direct_store_max_concurrent_nodes == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "direct store concurrency limit is invalid",
            ));
        }
        let missing = || {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "worker session is not fully configured",
            )
        };
        Ok(SessionContext {
            input: self.input,
            output: self.output,
            limits: self.limits,
            backend_targets: self.backend_targets.ok_or_else(missing)?,
            running_disconnect_policy: self.running_disconnect_policy.ok_or_else(missing)?,
            output_retention: self.output_retention.ok_or_else(missing)?,
            output_hook: self.output_hook,
            publication_policy: self.publication_policy.validate()?,
            retain_original_derivations: self.retain_original_derivations,
            output_substitution: self.output_substitution,
            maximum_retained_input_bytes: self.maximum_retained_input_bytes.ok_or_else(missing)?,
            stored_build_limits: self.stored_build_limits.ok_or_else(missing)?,
            direct_store_keep_going: self.direct_store_keep_going,
            direct_store_continue_after_failure: self.direct_store_continue_after_failure,
            direct_store_speculative_dependents: self.direct_store_speculative_dependents,
            direct_store_max_concurrent_nodes: self.direct_store_max_concurrent_nodes,
            node_resources: self.node_resources.ok_or_else(missing)?,
            store_query: self.store_query.ok_or_else(missing)?,
            build_executor: self.build_executor.ok_or_else(missing)?,
            store_export: self.store_export.ok_or_else(missing)?,
            store_import: self.store_import.ok_or_else(missing)?,
            store_closure: self.store_closure.ok_or_else(missing)?,
            store_retention: self.store_retention.ok_or_else(missing)?,
            store_substitution: self.store_substitution.ok_or_else(missing)?,
            database: self.database.ok_or_else(missing)?,
            session_id: self.session_id.ok_or_else(missing)?,
            audit_subject: self.audit_subject.ok_or_else(missing)?,
            quota_subject: self.quota_subject.ok_or_else(missing)?,
            audit: self.audit,
            transfer_limits: self.transfer_limits.ok_or_else(missing)?,
            object_admission: self.object_admission.ok_or_else(missing)?,
            rate_admission: self.rate_admission.ok_or_else(missing)?,
            disk_reserve: self.disk_reserve.ok_or_else(missing)?,
            disk_probe: self.disk_probe.ok_or_else(missing)?,
            shared_builds: self.shared_builds.ok_or_else(missing)?,
            shared_build_scheduler: self.shared_build_scheduler.ok_or_else(missing)?,
            scheduling_limits: self.scheduling_limits.ok_or_else(missing)?,
        })
    }
}
