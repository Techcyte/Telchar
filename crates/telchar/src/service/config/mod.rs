//! Parses and validates strict service configuration for identity, scheduling, stores, and every backend kind.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::net::SocketAddr;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;

use crate::backend::{BackendKind, BackendTarget};
use crate::service::deployment::{OutputRetention, RunningDisconnectPolicy};

pub const DEFAULT_CONFIG_PATH: &str = "/etc/telchar/telchar.toml";
const DEFAULT_MAXIMUM_IPC_SESSIONS: usize = 256;
const MAXIMUM_IPC_SESSIONS: usize = 65_536;
const DEFAULT_OWNERSHIP_RENEWAL_SECONDS: u64 = 5;
const DEFAULT_OWNERSHIP_LEASE_SECONDS: u64 = 20;
const MAXIMUM_OWNERSHIP_LEASE_SECONDS: u64 = 24 * 60 * 60;
const DEFAULT_NOMAD_CALLBACK_BIND: &str = "0.0.0.0:7443";
const DEFAULT_NOMAD_CALLBACK_PUBLIC_URL: &str = "ws://127.0.0.1:7443/callback";
const DEFAULT_NOMAD_CALLBACK_MAXIMUM_CONNECTIONS: usize = 64;
const DEFAULT_NOMAD_CALLBACK_MAXIMUM_HEADER_BYTES: usize = 16 * 1024;
const DEFAULT_NOMAD_CALLBACK_MAXIMUM_BODY_BYTES: usize = 64 * 1024;
const DEFAULT_NOMAD_CALLBACK_AUTHENTICATION_REQUEST_TIMEOUT_SECONDS: u64 = 10;
const DEFAULT_NOMAD_CALLBACK_SHUTDOWN_DRAIN_TIMEOUT_SECONDS: u64 = 30;
const DEFAULT_NOMAD_CALLBACK_MAXIMUM_JWKS_BYTES: usize = 1024 * 1024;
const DEFAULT_NOMAD_CALLBACK_MAXIMUM_RETAINED_NONCES: usize = 65_536;
const MAXIMUM_NOMAD_CALLBACK_CONNECTIONS: usize = 65_536;
const MAXIMUM_NOMAD_CALLBACK_HEADER_BYTES: usize = 1024 * 1024;
const MAXIMUM_NOMAD_CALLBACK_BODY_BYTES: usize = 64 * 1024 * 1024;
const MAXIMUM_CREDENTIAL_MAPPINGS: usize = 4_096;
const MAXIMUM_CREDENTIAL_ID_BYTES: usize = 1_024;
const MAXIMUM_SUBJECT_BYTES: usize = 256;
const MAXIMUM_STATIC_SSH_BACKENDS: usize = 256;
const MAXIMUM_NOMAD_BACKENDS: usize = 256;
const MAXIMUM_NOMAD_CONSTRAINTS: usize = 64;
const MAXIMUM_NOMAD_RESOURCE_PROFILES: usize = 64;
const MAXIMUM_NOMAD_CONSTRAINT_FIELD_BYTES: usize = 1_024;
const DEFAULT_NOMAD_PRIORITY: u8 = 50;
const MINIMUM_NOMAD_PRIORITY: u8 = 1;
const MAXIMUM_NOMAD_PRIORITY: u8 = 100;
const MAXIMUM_BACKEND_CONCURRENT_BUILDS: usize = 65_536;
const MAXIMUM_NOMAD_ENDPOINT_BYTES: usize = 2_048;
const MAXIMUM_NOMAD_DRIVER_CONFIG_BYTES: usize = 16 * 1024;
const MAXIMUM_NOMAD_DRIVER_CONFIG_ENTRIES: usize = 256;
const MAXIMUM_NOMAD_DRIVER_CONFIG_DEPTH: usize = 4;
const MAXIMUM_NOMAD_RESOURCE: u64 = 16 * 1024 * 1024;
const MAXIMUM_NOMAD_POLL_INTERVAL_SECONDS: u64 = 300;
const MAXIMUM_NOMAD_RUNTIME_LIMIT_SECONDS: u64 = 7 * 24 * 60 * 60;
const MAXIMUM_NOMAD_RETRIES: usize = 100;
const DEFAULT_NOMAD_MAXIMUM_MANIFEST_PATHS: usize = 65_536;
const DEFAULT_NOMAD_MAXIMUM_MANIFEST_BYTES: u64 = 8 * 1024 * 1024;
const DEFAULT_NOMAD_MAXIMUM_INPUT_NAR_BYTES: u64 = 16 * 1024 * 1024 * 1024;
const DEFAULT_NOMAD_MAXIMUM_TOTAL_INPUT_BYTES: u64 = 64 * 1024 * 1024 * 1024;
const DEFAULT_NOMAD_MAXIMUM_OUTPUT_NAR_BYTES: u64 = 16 * 1024 * 1024 * 1024;
const DEFAULT_NOMAD_MAXIMUM_TOTAL_OUTPUT_BYTES: u64 = 64 * 1024 * 1024 * 1024;
const DEFAULT_NOMAD_MAXIMUM_FRAME_METADATA_BYTES: usize = 1024 * 1024;
const DEFAULT_NOMAD_STREAM_BUFFER_BYTES: usize = 256 * 1024;
const DEFAULT_NOMAD_MAXIMUM_LIVE_LOG_CHUNK_BYTES: usize = 64 * 1024;
const DEFAULT_NOMAD_LIVE_LOG_QUEUE_BYTES: usize = 1024 * 1024;
const DEFAULT_NOMAD_TRANSFER_IDLE_TIMEOUT_SECONDS: u64 = 30;
const DEFAULT_NOMAD_SETUP_TIMEOUT_SECONDS: u64 = 300;
const DEFAULT_NOMAD_OUTPUT_COLLECTION_TIMEOUT_SECONDS: u64 = 1_800;
const DEFAULT_NOMAD_MAXIMUM_CONNECTION_LIFETIME_SECONDS: u64 = 3_600;
const DEFAULT_NOMAD_AUTHENTICATION_LIFETIME_SECONDS: u64 = 300;
const DEFAULT_NOMAD_CLOCK_SKEW_SECONDS: u64 = 30;
const DEFAULT_NOMAD_NONCE_RETENTION_SECONDS: u64 = 600;
const DEFAULT_NOMAD_RECONNECT_TIMEOUT_SECONDS: u64 = 30;
const DEFAULT_NOMAD_MAXIMUM_DIAGNOSTIC_BYTES: usize = 64 * 1024;
const MAXIMUM_NOMAD_TRANSFER_PATHS: usize = 1_000_000;
const MAXIMUM_NOMAD_TRANSFER_BYTES: u64 = i64::MAX as u64;
const MAXIMUM_NOMAD_TRANSFER_MEMORY_BYTES: usize = 64 * 1024 * 1024;
const MAXIMUM_NOMAD_TRANSFER_TIMEOUT_SECONDS: u64 = 24 * 60 * 60;
const MAXIMUM_NOMAD_AUTHENTICATION_SECONDS: u64 = 60 * 60;
const MAXIMUM_NOMAD_NONCE_RETENTION_SECONDS: u64 = 24 * 60 * 60;
const MAXIMUM_NOMAD_STORE_URI_BYTES: usize = 2_048;
const DEFAULT_MAXIMUM_QUEUED_BUILDS: usize = 65_536;
const DEFAULT_MAXIMUM_ACTIVE_BUILDS: usize = 65_536;
const MAXIMUM_SCHEDULING_BUILDS: usize = 65_536;
const MAXIMUM_QUOTA_SUBJECTS: usize = 4_096;
const DEFAULT_BACKEND_PERMIT_WAIT_SECONDS: u64 = 30;
const MAXIMUM_BACKEND_PERMIT_WAIT_SECONDS: u64 = 3_600;
const MAXIMUM_SSH_DESTINATION_BYTES: usize = 512;
const DEFAULT_STATIC_SSH_READY_CHECK_INTERVAL_SECONDS: u64 = 5 * 60;
const DEFAULT_STATIC_SSH_UNAVAILABLE_CHECK_INTERVAL_SECONDS: u64 = 60;
const DEFAULT_STATIC_SSH_CHECK_TIMEOUT_SECONDS: u64 = 10;
const MAXIMUM_STATIC_SSH_CHECK_INTERVAL_SECONDS: u64 = 24 * 60 * 60;
const MAXIMUM_STATIC_SSH_CHECK_TIMEOUT_SECONDS: u64 = 5 * 60;
const MAXIMUM_STATIC_SSH_CONSUL_SOURCES: usize = 64;
const MAXIMUM_STATIC_SSH_CONSUL_TAGS: usize = 64;
const MAXIMUM_STATIC_SSH_CONSUL_REFRESH_SECONDS: u64 = 24 * 60 * 60;
const MAXIMUM_STATIC_SSH_CONSUL_REQUEST_TIMEOUT_SECONDS: u64 = 5 * 60;
const SYSTEM_SSH_PROGRAM: &str = "/usr/bin/ssh";
const PACKAGED_SSH_PROGRAM: Option<&str> = option_env!("TELCHAR_DEFAULT_SSH_PROGRAM");

#[derive(Clone, Debug, PartialEq)]
pub struct HistoryRetention {
    pub maximum_snapshot_bytes: usize,
    pub retention: Duration,
    pub maximum_builds: usize,
    pub destination: Option<PathBuf>,
    pub s3: Option<HistoryS3>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct HistoryS3 {
    pub endpoint: String,
    pub region: String,
    pub credentials_file: PathBuf,
    pub timeout: Duration,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LogRetention {
    pub retention_days: u64,
    pub directory: PathBuf,
    pub maximum_bytes: u64,
    pub maximum_queue_bytes: usize,
    pub maximum_captures: usize,
    pub maximum_spool_bytes: u64,
    pub destination: Option<PathBuf>,
    pub s3: Option<HistoryS3>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ServiceConfig {
    retain_original_derivations: bool,
    output_substitution: OutputSubstitution,
    producer_affinity_priority: bool,
    route_trivial_local: bool,
    local_trivial_backend: Option<String>,
    local_trivial_slots: usize,
    running_disconnect_policy: RunningDisconnectPolicy,
    direct_store_speculative_dependents: bool,
    direct_store_keep_going: bool,
    direct_store_continue_after_failure: bool,
    direct_store_max_concurrent_nodes: usize,
    output_retention: OutputRetention,
    lifecycle_detail_retention: Duration,
    history_retention: Option<HistoryRetention>,
    log_retention: Option<LogRetention>,
    maximum_retained_input_bytes: u64,
    stored_build_limits: crate::build::StoredBuildLimits,
    audit_enabled: bool,
    output_hook: Option<crate::service::output_hook::OutputHook>,
    post_build_hook: Option<crate::service::post_build_hook::PostBuildHook>,
    hook_delivery_policy: crate::service::hook_delivery::HookDeliveryPolicy,
    publication_policy: crate::service::hook_delivery::PublicationPolicy,
    database_url: Option<String>,
    ownership_renewal_interval: Duration,
    ownership_lease_duration: Duration,
    ipc_socket: Option<PathBuf>,
    maximum_ipc_sessions: usize,
    nomad_callback: Option<NomadCallbackConfig>,
    credential_mappings: BTreeMap<String, CredentialMapping>,
    default_scheduling_limits: SchedulingLimits,
    subject_scheduling_limits: BTreeMap<String, SchedulingLimits>,
    backend_permit_wait: Duration,
    local_backend: Option<LocalBackendConfig>,
    static_ssh_backends: Vec<StaticSshBackendConfig>,
    static_ssh_consul: Vec<StaticSshConsulConfig>,
    static_ssh_ec2: Vec<StaticSshEc2Config>,
    nomad_backends: Vec<NomadBackendConfig>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StaticSshReloadChanges {
    pub added: usize,
    pub removed: usize,
}

impl ServiceConfig {
    pub fn load() -> io::Result<Self> {
        Self::load_with_environment(Path::new(DEFAULT_CONFIG_PATH), |name| {
            std::env::var_os(name)
        })
    }

    pub fn load_from_default(path: &Path) -> io::Result<Self> {
        Self::load_path(path, false, &|name| std::env::var_os(name))
    }

    pub fn load_with_environment(
        default_path: &Path,
        environment: impl Fn(&str) -> Option<std::ffi::OsString>,
    ) -> io::Result<Self> {
        match environment("TELCHAR_CONFIG") {
            Some(path) => Self::load_path(Path::new(&path), true, &environment),
            None => Self::load_path(default_path, false, &environment),
        }
    }

    pub fn retain_original_derivations(&self) -> bool {
        self.retain_original_derivations
    }

    pub fn output_substitution(&self) -> OutputSubstitution {
        self.output_substitution
    }

    pub fn running_disconnect_policy(&self) -> RunningDisconnectPolicy {
        self.running_disconnect_policy
    }

    pub fn direct_store_speculative_dependents(&self) -> bool {
        self.direct_store_speculative_dependents
    }

    pub fn direct_store_keep_going(&self) -> bool {
        self.direct_store_keep_going
    }

    pub fn direct_store_continue_after_failure(&self) -> bool {
        self.direct_store_continue_after_failure
    }

    pub fn direct_store_max_concurrent_nodes(&self) -> usize {
        self.direct_store_max_concurrent_nodes
    }

    pub fn output_retention(&self) -> OutputRetention {
        self.output_retention
    }

    pub fn lifecycle_detail_retention(&self) -> Duration {
        self.lifecycle_detail_retention
    }

    pub fn log_retention(&self) -> Option<&LogRetention> {
        self.log_retention.as_ref()
    }

    pub fn history_retention(&self) -> Option<&HistoryRetention> {
        self.history_retention.as_ref()
    }

    pub fn maximum_retained_input_bytes(&self) -> u64 {
        self.maximum_retained_input_bytes
    }

    pub fn stored_build_limits(&self) -> crate::build::StoredBuildLimits {
        self.stored_build_limits
    }

    pub fn audit_enabled(&self) -> bool {
        self.audit_enabled
    }

    pub fn output_hook(&self) -> Option<&crate::service::output_hook::OutputHook> {
        self.output_hook.as_ref()
    }

    pub fn post_build_hook(&self) -> Option<&crate::service::post_build_hook::PostBuildHook> {
        self.post_build_hook.as_ref()
    }

    pub fn hook_delivery_policy(&self) -> crate::service::hook_delivery::HookDeliveryPolicy {
        self.hook_delivery_policy
    }

    pub fn publication_policy(&self) -> crate::service::hook_delivery::PublicationPolicy {
        self.publication_policy
    }

    pub fn database_url(&self) -> Option<&str> {
        self.database_url.as_deref()
    }

    pub fn require_database_url(&self) -> io::Result<&str> {
        self.database_url
            .as_deref()
            .ok_or_else(|| invalid("database URL is not configured"))
    }

    pub fn ownership_renewal_interval(&self) -> Duration {
        self.ownership_renewal_interval
    }

    pub fn ownership_lease_duration(&self) -> Duration {
        self.ownership_lease_duration
    }

    pub fn ipc_socket(&self) -> Option<&Path> {
        self.ipc_socket.as_deref()
    }

    pub fn require_ipc_socket(&self) -> io::Result<&Path> {
        self.ipc_socket
            .as_deref()
            .ok_or_else(|| invalid("IPC socket is not configured"))
    }

    pub fn maximum_ipc_sessions(&self) -> usize {
        self.maximum_ipc_sessions
    }

    pub fn nomad_callback(&self) -> Option<&NomadCallbackConfig> {
        self.nomad_callback.as_ref()
    }

    pub fn credential_mapping(&self, credential_id: &str) -> Option<&CredentialMapping> {
        self.credential_mappings.get(credential_id)
    }

    pub fn scheduling_limits(&self, quota_subject: &str) -> SchedulingLimits {
        self.subject_scheduling_limits
            .get(quota_subject)
            .copied()
            .unwrap_or(self.default_scheduling_limits)
    }

    pub fn backend_permit_wait(&self) -> Duration {
        self.backend_permit_wait
    }

    pub fn producer_affinity_priority(&self) -> bool {
        self.producer_affinity_priority
    }

    pub fn route_trivial_local(&self) -> bool {
        self.route_trivial_local
    }

    pub fn local_trivial_backend(&self) -> Option<&str> {
        self.local_trivial_backend.as_deref()
    }

    pub fn local_trivial_slots(&self) -> usize {
        self.local_trivial_slots
    }

    pub fn local_backend(&self) -> Option<&LocalBackendConfig> {
        self.local_backend.as_ref()
    }

    pub fn static_ssh_backends(&self) -> &[StaticSshBackendConfig] {
        &self.static_ssh_backends
    }

    pub fn static_ssh_ec2(&self) -> &[StaticSshEc2Config] {
        &self.static_ssh_ec2
    }

    pub fn static_ssh_consul(&self) -> &[StaticSshConsulConfig] {
        &self.static_ssh_consul
    }

    pub(crate) fn replace_static_ssh_backends(
        &mut self,
        static_ssh_backends: Vec<StaticSshBackendConfig>,
    ) {
        self.static_ssh_backends = static_ssh_backends;
    }

    pub fn nomad_backends(&self) -> &[NomadBackendConfig] {
        &self.nomad_backends
    }

    pub fn validate_static_ssh_reload(
        &self,
        replacement: &Self,
    ) -> io::Result<StaticSshReloadChanges> {
        if self.retain_original_derivations != replacement.retain_original_derivations
            || self.output_substitution != replacement.output_substitution
            || self.producer_affinity_priority != replacement.producer_affinity_priority
            || self.route_trivial_local != replacement.route_trivial_local
            || self.local_trivial_backend != replacement.local_trivial_backend
            || self.local_trivial_slots != replacement.local_trivial_slots
            || self.direct_store_speculative_dependents
                != replacement.direct_store_speculative_dependents
            || self.direct_store_keep_going != replacement.direct_store_keep_going
            || self.direct_store_continue_after_failure
                != replacement.direct_store_continue_after_failure
            || self.direct_store_max_concurrent_nodes
                != replacement.direct_store_max_concurrent_nodes
            || self.running_disconnect_policy != replacement.running_disconnect_policy
            || self.output_retention != replacement.output_retention
            || self.lifecycle_detail_retention != replacement.lifecycle_detail_retention
            || self.history_retention != replacement.history_retention
            || self.log_retention != replacement.log_retention
            || self.maximum_retained_input_bytes != replacement.maximum_retained_input_bytes
            || self.stored_build_limits != replacement.stored_build_limits
            || self.audit_enabled != replacement.audit_enabled
            || self.output_hook != replacement.output_hook
            || self.post_build_hook != replacement.post_build_hook
            || self.hook_delivery_policy != replacement.hook_delivery_policy
            || self.publication_policy != replacement.publication_policy
            || self.database_url != replacement.database_url
            || self.ownership_renewal_interval != replacement.ownership_renewal_interval
            || self.ownership_lease_duration != replacement.ownership_lease_duration
            || self.ipc_socket != replacement.ipc_socket
            || self.maximum_ipc_sessions != replacement.maximum_ipc_sessions
            || self.nomad_callback != replacement.nomad_callback
            || self.credential_mappings != replacement.credential_mappings
            || self.default_scheduling_limits != replacement.default_scheduling_limits
            || self.subject_scheduling_limits != replacement.subject_scheduling_limits
            || self.backend_permit_wait != replacement.backend_permit_wait
            || self.local_backend != replacement.local_backend
            || self.static_ssh_consul != replacement.static_ssh_consul
            || self.static_ssh_ec2 != replacement.static_ssh_ec2
            || self.nomad_backends != replacement.nomad_backends
        {
            return Err(invalid("configuration reload changes immutable settings"));
        }
        for backend in &self.static_ssh_backends {
            if let Some(candidate) = replacement
                .static_ssh_backends
                .iter()
                .find(|candidate| candidate.target().name() == backend.target().name())
                && candidate != backend
            {
                return Err(invalid(
                    "configuration reload changes an existing static SSH backend",
                ));
            }
        }
        let added = replacement
            .static_ssh_backends
            .iter()
            .filter(|backend| {
                !self
                    .static_ssh_backends
                    .iter()
                    .any(|current| current.target().name() == backend.target().name())
            })
            .count();
        let removed = self
            .static_ssh_backends
            .iter()
            .filter(|backend| {
                !replacement
                    .static_ssh_backends
                    .iter()
                    .any(|candidate| candidate.target().name() == backend.target().name())
            })
            .count();
        Ok(StaticSshReloadChanges { added, removed })
    }

    pub fn backend_targets(&self) -> impl Iterator<Item = &BackendTarget> {
        self.local_backend
            .iter()
            .map(LocalBackendConfig::target)
            .chain(
                self.static_ssh_backends
                    .iter()
                    .map(StaticSshBackendConfig::target),
            )
            .chain(self.nomad_backends.iter().map(NomadBackendConfig::target))
    }

    pub fn system_features(&self) -> BTreeMap<&str, std::collections::BTreeSet<&str>> {
        let mut systems: BTreeMap<&str, std::collections::BTreeSet<&str>> = BTreeMap::new();
        for target in self.backend_targets() {
            let features = systems.entry(target.system()).or_default();
            features.extend(target.features().iter().map(String::as_str));
        }
        systems
    }

    fn load_path(
        path: &Path,
        required: bool,
        environment: &impl Fn(&str) -> Option<std::ffi::OsString>,
    ) -> io::Result<Self> {
        let raw = match fs::read_to_string(path) {
            Ok(raw) => RawServiceConfig::parse(&raw)?,
            Err(error) if !required && error.kind() == io::ErrorKind::NotFound => {
                RawServiceConfig::default()
            }
            Err(_) => return Err(invalid("service configuration could not be read")),
        };
        Self::build(raw, environment)
    }

    fn build(
        mut raw: RawServiceConfig,
        environment: &impl Fn(&str) -> Option<std::ffi::OsString>,
    ) -> io::Result<Self> {
        let replacement_mapping_file =
            environment_path(environment, "TELCHAR_IDENTITY_MAPPINGS_FILE")?;
        if let Some(path) = replacement_mapping_file {
            let contents = fs::read_to_string(path)
                .map_err(|_| invalid("identity mapping file could not be read"))?;
            raw.identity = Some(IdentityConfig {
                credentials: RawIdentityConfig::parse(&contents)?.credentials,
            });
        }

        let output_retention =
            match environment_string(environment, "TELCHAR_OUTPUT_RETENTION_SECONDS")? {
                Some(value) => parse_retention(&value)?,
                None => raw
                    .output_retention_seconds
                    .map(|seconds| parse_retention(&seconds.to_string()))
                    .transpose()?
                    .unwrap_or_default(),
            };
        let lifecycle_detail_retention_days = raw.lifecycle_detail_retention_days.unwrap_or(30);
        if !(1..=3650).contains(&lifecycle_detail_retention_days) {
            return Err(invalid("lifecycle detail retention days are invalid"));
        }
        let lifecycle_detail_retention =
            Duration::from_secs(lifecycle_detail_retention_days * 86400);
        let log_retention = raw
            .log_retention
            .map(|section| {
                if !(1..=3650).contains(&section.retention_days)
                    || !section.directory.is_absolute()
                    || !(1..=8 * 1024 * 1024).contains(&section.maximum_bytes)
                    || !(1..=16 * 1024 * 1024).contains(&section.maximum_queue_bytes)
                    || !(1..=64).contains(&section.maximum_captures)
                    || section.maximum_spool_bytes
                        < section
                            .maximum_bytes
                            .saturating_mul(2)
                            .saturating_add(65536)
                    || section.maximum_spool_bytes > 1024 * 1024 * 1024 * 1024
                    || (section.destination.is_some() && section.s3.is_some())
                    || section
                        .destination
                        .as_ref()
                        .is_some_and(|path| !path.is_absolute())
                {
                    return Err(invalid("log retention bounds are invalid"));
                }
                let s3 = section
                    .s3
                    .map(|s3| {
                        let timeout = Duration::from_secs(s3.timeout_seconds.unwrap_or(30));
                        validate_protected_file(
                            s3.credentials_file.clone(),
                            "archive credentials file is invalid",
                        )?;
                        crate::service::archive::S3Archive::new(
                            &s3.endpoint,
                            &s3.region,
                            aws_credential_types::Credentials::new(
                                "validation",
                                "validation",
                                None,
                                None,
                                "configuration",
                            ),
                            timeout,
                        )?;
                        Ok::<_, io::Error>(HistoryS3 {
                            endpoint: s3.endpoint,
                            region: s3.region,
                            credentials_file: s3.credentials_file,
                            timeout,
                        })
                    })
                    .transpose()?;
                Ok(LogRetention {
                    retention_days: section.retention_days,
                    destination: section.destination,
                    s3,
                    directory: section.directory,
                    maximum_bytes: section.maximum_bytes,
                    maximum_queue_bytes: section.maximum_queue_bytes,
                    maximum_captures: section.maximum_captures,
                    maximum_spool_bytes: section.maximum_spool_bytes,
                })
            })
            .transpose()?;
        let history_retention = raw
            .history_retention
            .map(|section| {
                let maximum_snapshot_bytes =
                    usize::try_from(section.maximum_snapshot_bytes.unwrap_or(
                        crate::persistence::DEFAULT_MAXIMUM_HISTORY_SNAPSHOT_BYTES as u64,
                    ))
                    .map_err(|_| invalid("history snapshot byte limit is invalid"))?;
                if maximum_snapshot_bytes == 0
                    || i64::try_from(maximum_snapshot_bytes).is_err()
                    || maximum_snapshot_bytes > isize::MAX as usize
                {
                    return Err(invalid("history snapshot byte limit is invalid"));
                }
                let maximum_builds = section.maximum_builds.unwrap_or(16);
                if !(1..=3650).contains(&section.retention_days)
                    || !(1..=256).contains(&maximum_builds)
                    || usize::from(section.discard)
                        + usize::from(section.destination.is_some())
                        + usize::from(section.s3.is_some())
                        != 1
                    || section
                        .destination
                        .as_ref()
                        .is_some_and(|path| !path.is_absolute())
                {
                    return Err(invalid("history retention policy is invalid"));
                }
                let s3 = section
                    .s3
                    .map(|s3| {
                        let timeout = Duration::from_secs(s3.timeout_seconds.unwrap_or(30));
                        validate_protected_file(
                            s3.credentials_file.clone(),
                            "archive credentials file is invalid",
                        )?;
                        crate::service::archive::S3Archive::new(
                            &s3.endpoint,
                            &s3.region,
                            aws_credential_types::Credentials::new(
                                "validation",
                                "validation",
                                None,
                                None,
                                "configuration",
                            ),
                            timeout,
                        )?;
                        Ok::<_, io::Error>(HistoryS3 {
                            endpoint: s3.endpoint,
                            region: s3.region,
                            credentials_file: s3.credentials_file,
                            timeout,
                        })
                    })
                    .transpose()?;
                Ok(HistoryRetention {
                    maximum_snapshot_bytes,
                    s3,
                    retention: Duration::from_secs(section.retention_days * 86400),
                    maximum_builds,
                    destination: section.destination,
                })
            })
            .transpose()?;
        let maximum_retained_input_bytes =
            match environment_string(environment, "TELCHAR_MAX_RETAINED_INPUT_BYTES")? {
                Some(value) => parse_positive_u64(&value, "retained input byte limit is invalid")?,
                None => raw
                    .maximum_retained_input_bytes
                    .unwrap_or(crate::service::deployment::DEFAULT_MAXIMUM_RETAINED_INPUT_BYTES),
            };
        if maximum_retained_input_bytes > i64::MAX as u64 {
            return Err(invalid("retained input byte limit is invalid"));
        }

        let direct_store_max_concurrent_nodes = raw.direct_store_max_concurrent_nodes.unwrap_or(8);
        if direct_store_max_concurrent_nodes == 0 {
            return Err(invalid("direct store concurrency limit is invalid"));
        }
        let defaults = crate::build::StoredBuildLimits::default();
        let stored_build_limits = crate::build::StoredBuildLimits::new(
            raw.maximum_stored_build_nodes
                .unwrap_or(defaults.maximum_nodes()),
            raw.maximum_stored_build_depth
                .unwrap_or(defaults.maximum_depth()),
            raw.maximum_stored_build_bytes
                .unwrap_or(defaults.maximum_bytes()),
        )?
        .with_read_workers(
            raw.stored_build_read_workers
                .unwrap_or(defaults.read_workers()),
        )?;

        let mut hook_delivery_policy = crate::service::hook_delivery::HookDeliveryPolicy::default();
        if let Some(section) = &raw.post_build_hook {
            hook_delivery_policy.concurrency = section
                .concurrency
                .unwrap_or(hook_delivery_policy.concurrency);
            hook_delivery_policy.maximum_attempts = section
                .maximum_attempts
                .unwrap_or(hook_delivery_policy.maximum_attempts);
            hook_delivery_policy.maximum_age = Duration::from_secs(
                section
                    .maximum_age_seconds
                    .unwrap_or(hook_delivery_policy.maximum_age.as_secs()),
            );
            hook_delivery_policy.initial_backoff = Duration::from_secs(
                section
                    .initial_backoff_seconds
                    .unwrap_or(hook_delivery_policy.initial_backoff.as_secs()),
            );
            hook_delivery_policy.maximum_backoff = Duration::from_secs(
                section
                    .maximum_backoff_seconds
                    .unwrap_or(hook_delivery_policy.maximum_backoff.as_secs()),
            );
        }
        let hook_delivery_policy = hook_delivery_policy.validate()?;
        let mut publication_policy = crate::service::hook_delivery::PublicationPolicy::default();
        if let Some(section) = &raw.post_build_hook {
            publication_policy.wait = section.wait.unwrap_or(publication_policy.wait);
            publication_policy.timeout = Duration::from_secs(
                section
                    .wait_timeout_seconds
                    .unwrap_or(publication_policy.timeout.as_secs()),
            );
            publication_policy.on_failure =
                section.on_failure.unwrap_or(publication_policy.on_failure);
        }
        let publication_policy = publication_policy.validate()?;
        let output_hook = raw
            .output_hook
            .map(|config| {
                crate::service::output_hook::OutputHook::new(
                    config.executable,
                    config.arguments,
                    Duration::from_secs(config.timeout_seconds.unwrap_or(300)),
                    config.maximum_input_bytes.unwrap_or(64 * 1024),
                )
            })
            .transpose()?;
        let post_build_hook = raw
            .post_build_hook
            .map(|config| {
                crate::service::post_build_hook::PostBuildHook::new(
                    config.executable,
                    config.arguments,
                    Duration::from_secs(config.timeout_seconds.unwrap_or(300)),
                    config.maximum_input_bytes.unwrap_or(64 * 1024),
                )
            })
            .transpose()?;

        let running_disconnect_policy =
            environment_string(environment, "TELCHAR_RUNNING_DISCONNECT_POLICY")?
                .or(raw.running_disconnect_policy)
                .map(|value| RunningDisconnectPolicy::parse(&value))
                .transpose()?
                .unwrap_or_default();

        let database = raw.database;
        let database_url = match environment_string(environment, "TELCHAR_DATABASE_URL")? {
            Some(value) => Some(nonempty(value, "database URL is invalid")?),
            None => database
                .as_ref()
                .and_then(|database| database.url_file.clone())
                .map(read_secret)
                .transpose()?,
        };
        let ownership_renewal_seconds = database
            .as_ref()
            .and_then(|database| database.ownership_renewal_seconds)
            .unwrap_or(DEFAULT_OWNERSHIP_RENEWAL_SECONDS);
        let ownership_lease_seconds = database
            .as_ref()
            .and_then(|database| database.ownership_lease_seconds)
            .unwrap_or(DEFAULT_OWNERSHIP_LEASE_SECONDS);
        if ownership_renewal_seconds == 0
            || ownership_lease_seconds > MAXIMUM_OWNERSHIP_LEASE_SECONDS
            || ownership_lease_seconds < ownership_renewal_seconds.saturating_mul(3)
        {
            return Err(invalid("database ownership durations are invalid"));
        }
        let ipc_socket = environment_path(environment, "TELCHAR_IPC_SOCKET")?
            .or_else(|| raw.ipc.as_ref().and_then(|ipc| ipc.socket.clone()));
        if ipc_socket.as_ref().is_some_and(|path| !path.is_absolute()) {
            return Err(invalid("IPC socket path is invalid"));
        }
        let maximum_ipc_sessions =
            match environment_string(environment, "TELCHAR_IPC_MAX_SESSIONS")? {
                Some(value) => parse_positive_usize(&value, "IPC session limit is invalid")?,
                None => raw
                    .ipc
                    .and_then(|ipc| ipc.maximum_sessions)
                    .unwrap_or(DEFAULT_MAXIMUM_IPC_SESSIONS),
            };
        if maximum_ipc_sessions > MAXIMUM_IPC_SESSIONS {
            return Err(invalid("IPC session limit is invalid"));
        }

        let credential_mappings = validate_mappings(
            raw.identity
                .map(|identity| identity.credentials)
                .unwrap_or_default(),
        )?;
        let scheduling = raw.scheduling.unwrap_or_default();
        if scheduling.subjects.len() > MAXIMUM_QUOTA_SUBJECTS {
            return Err(invalid("scheduling subject count exceeds limit"));
        }
        let default_scheduling_limits =
            validate_scheduling_limits(scheduling.default.unwrap_or(RawSchedulingLimits {
                maximum_queued_builds: DEFAULT_MAXIMUM_QUEUED_BUILDS,
                maximum_active_builds: DEFAULT_MAXIMUM_ACTIVE_BUILDS,
            }))?;
        let subject_scheduling_limits = scheduling
            .subjects
            .into_iter()
            .map(|(subject, limits)| {
                let subject = validate_subject(subject, "quota subject is invalid")?;
                Ok((subject, validate_scheduling_limits(limits)?))
            })
            .collect::<io::Result<BTreeMap<_, _>>>()?;
        let backends = raw.backends.unwrap_or_default();
        let backend_permit_wait_seconds = backends
            .permit_wait_seconds
            .unwrap_or(DEFAULT_BACKEND_PERMIT_WAIT_SECONDS);
        if backend_permit_wait_seconds == 0
            || backend_permit_wait_seconds > MAXIMUM_BACKEND_PERMIT_WAIT_SECONDS
        {
            return Err(invalid("backend permit wait is invalid"));
        }
        let local_backend = backends.local.map(validate_local_backend).transpose()?;
        let route_trivial_local = raw.route_trivial_local.unwrap_or(true);
        if !route_trivial_local
            && local_backend
                .as_ref()
                .is_some_and(|local| local.trivial_only())
        {
            return Err(invalid("trivial_only requires route_trivial_local"));
        }
        let local_trivial_backend = raw.local_trivial_backend;
        let local_trivial_slots = raw.local_trivial_slots.unwrap_or(4);
        validate_backend_capacity(local_trivial_slots)?;
        if route_trivial_local
            && !local_backend.as_ref().is_some_and(|local| {
                local_trivial_backend.as_deref() == Some(local.target().name())
            })
        {
            return Err(invalid(
                "local_trivial_backend must name the configured local backend when route_trivial_local is enabled",
            ));
        }

        let (static_ssh_backends, static_ssh_consul, static_ssh_ec2) =
            validate_ssh_backends(backends.ssh)?;
        let nomad_callback = match (backends.nomad.is_empty(), backends.nomad_callback) {
            (true, None) => None,
            (true, Some(_)) => {
                return Err(invalid("Nomad callback requires a Nomad backend"));
            }
            (false, callback) => Some(validate_nomad_callback(callback.unwrap_or_default())?),
        };
        let mut nomad_backends = match nomad_callback.as_ref() {
            Some(callback) => validate_nomad_backends(backends.nomad, callback.public_url())?,
            None => Vec::new(),
        };
        for backend in &mut nomad_backends {
            backend.producer_affinity_priority = raw.producer_affinity_priority.unwrap_or(true);
        }
        validate_unique_backend_names(
            local_backend.as_ref(),
            &static_ssh_backends,
            &nomad_backends,
        )?;
        Ok(Self {
            retain_original_derivations: raw.retain_original_derivations.unwrap_or(true),
            output_substitution: raw.output_substitution.unwrap_or_default(),
            direct_store_speculative_dependents: raw
                .direct_store_speculative_dependents
                .unwrap_or(true),
            producer_affinity_priority: raw.producer_affinity_priority.unwrap_or(true),
            direct_store_keep_going: raw.direct_store_keep_going.unwrap_or(false),
            direct_store_continue_after_failure: raw
                .direct_store_continue_after_failure
                .unwrap_or(true),
            direct_store_max_concurrent_nodes,
            running_disconnect_policy,
            output_retention,
            lifecycle_detail_retention,
            history_retention,
            log_retention,
            maximum_retained_input_bytes,
            stored_build_limits,
            audit_enabled: raw.audit.unwrap_or_default().enabled,
            output_hook,
            post_build_hook,
            hook_delivery_policy,
            publication_policy,
            database_url,
            ownership_renewal_interval: Duration::from_secs(ownership_renewal_seconds),
            ownership_lease_duration: Duration::from_secs(ownership_lease_seconds),
            ipc_socket,
            maximum_ipc_sessions,
            nomad_callback,
            credential_mappings,
            default_scheduling_limits,
            subject_scheduling_limits,
            backend_permit_wait: Duration::from_secs(backend_permit_wait_seconds),
            route_trivial_local,
            local_trivial_backend,
            local_trivial_slots,
            local_backend,
            static_ssh_backends,
            static_ssh_consul,
            static_ssh_ec2,
            nomad_backends,
        })
    }
}

mod model;
mod raw;
mod validation;

pub use model::*;
use raw::*;
use validation::*;

mod helpers;

use helpers::*;
