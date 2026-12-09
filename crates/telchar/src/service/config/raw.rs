use super::*;

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawServiceConfig {
    pub(super) retain_original_derivations: Option<bool>,
    pub(super) output_substitution: Option<OutputSubstitution>,
    pub(super) producer_affinity_priority: Option<bool>,
    pub(super) route_trivial_local: Option<bool>,
    pub(super) local_trivial_backend: Option<String>,
    pub(super) local_trivial_slots: Option<usize>,
    pub(super) running_disconnect_policy: Option<String>,
    pub(super) direct_store_speculative_dependents: Option<bool>,
    pub(super) direct_store_keep_going: Option<bool>,
    pub(super) direct_store_continue_after_failure: Option<bool>,
    pub(super) direct_store_max_concurrent_nodes: Option<usize>,
    pub(super) output_retention_seconds: Option<u64>,
    pub(super) lifecycle_detail_retention_days: Option<u64>,
    pub(super) history_retention: Option<HistoryRetentionSection>,
    pub(super) log_retention: Option<LogRetentionSection>,
    pub(super) maximum_retained_input_bytes: Option<u64>,
    pub(super) maximum_stored_build_nodes: Option<usize>,
    pub(super) maximum_stored_build_depth: Option<usize>,
    pub(super) maximum_stored_build_bytes: Option<u64>,
    pub(super) stored_build_read_workers: Option<usize>,
    pub(super) output_hook: Option<OutputHookSection>,
    pub(super) post_build_hook: Option<PostBuildHookSection>,
    pub(super) audit: Option<AuditSection>,
    pub(super) database: Option<DatabaseSection>,
    pub(super) ipc: Option<IpcSection>,
    pub(super) identity: Option<IdentityConfig>,
    pub(super) scheduling: Option<SchedulingConfig>,
    pub(super) backends: Option<BackendConfig>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LogRetentionSection {
    pub(super) retention_days: u64,
    pub(super) directory: PathBuf,
    pub(super) maximum_bytes: u64,
    pub(super) maximum_queue_bytes: usize,
    pub(super) maximum_captures: usize,
    pub(super) maximum_spool_bytes: u64,
    pub(super) destination: Option<PathBuf>,
    pub(super) s3: Option<HistoryS3Section>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AuditSection {
    #[serde(default)]
    pub(super) enabled: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct HistoryRetentionSection {
    pub(super) maximum_snapshot_bytes: Option<u64>,
    pub(super) retention_days: u64,
    pub(super) maximum_builds: Option<usize>,
    pub(super) destination: Option<PathBuf>,
    pub(super) s3: Option<HistoryS3Section>,
    #[serde(default)]
    pub(super) discard: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct HistoryS3Section {
    pub(super) endpoint: String,
    pub(super) region: String,
    pub(super) credentials_file: PathBuf,
    pub(super) timeout_seconds: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PostBuildHookSection {
    pub(super) executable: PathBuf,
    pub(super) wait: Option<bool>,
    pub(super) wait_timeout_seconds: Option<u64>,
    pub(super) on_failure: Option<crate::service::hook_delivery::PublicationFailure>,
    #[serde(default)]
    pub(super) arguments: Vec<String>,
    pub(super) timeout_seconds: Option<u64>,
    pub(super) maximum_input_bytes: Option<usize>,
    pub(super) concurrency: Option<usize>,
    pub(super) maximum_attempts: Option<i32>,
    pub(super) maximum_age_seconds: Option<u64>,
    pub(super) initial_backoff_seconds: Option<u64>,
    pub(super) maximum_backoff_seconds: Option<u64>,
}

impl RawServiceConfig {
    pub(super) fn parse(raw: &str) -> io::Result<Self> {
        toml::from_str(raw).map_err(|error: toml::de::Error| {
            if let Some(offset) = error.span().map(|span| {
                let offset = span.start;
                if raw.as_bytes().get(offset) == Some(&b'\n')
                    && raw.as_bytes().get(offset.saturating_sub(1)) != Some(&b'\n')
                {
                    offset.saturating_sub(1)
                } else {
                    offset
                }
            }) && let Some(prefix) = raw.get(..offset)
            {
                let line = prefix.bytes().filter(|byte| *byte == b'\n').count() + 1;
                let column = prefix
                    .rsplit('\n')
                    .next()
                    .unwrap_or_default()
                    .chars()
                    .count()
                    + 1;
                tracing::error!(
                    event = "configuration.parse_failed",
                    line,
                    column,
                    "service configuration parse failed"
                );
            } else {
                tracing::error!(
                    event = "configuration.parse_failed",
                    "service configuration parse failed"
                );
            }
            invalid("service configuration is invalid")
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DatabaseSection {
    pub(super) url_file: Option<PathBuf>,
    pub(super) ownership_renewal_seconds: Option<u64>,
    pub(super) ownership_lease_seconds: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct IpcSection {
    pub(super) socket: Option<PathBuf>,
    pub(super) maximum_sessions: Option<usize>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawNomadCallbackConfig {
    pub(super) bind: Option<String>,
    pub(super) public_url: Option<String>,
    pub(super) maximum_connections: Option<usize>,
    pub(super) maximum_header_bytes: Option<usize>,
    pub(super) maximum_body_bytes: Option<usize>,
    pub(super) authentication_request_timeout_seconds: Option<u64>,
    pub(super) shutdown_drain_timeout_seconds: Option<u64>,
    pub(super) maximum_jwks_bytes: Option<usize>,
    pub(super) maximum_retained_nonces: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct IdentityConfig {
    #[serde(default)]
    pub(super) credentials: BTreeMap<String, RawCredentialMapping>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawIdentityConfig {
    #[serde(default)]
    pub(super) credentials: BTreeMap<String, RawCredentialMapping>,
}

impl RawIdentityConfig {
    pub(super) fn parse(raw: &str) -> io::Result<Self> {
        toml::from_str(raw).map_err(|_| invalid("identity mapping file is invalid"))
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SchedulingConfig {
    pub(super) default: Option<RawSchedulingLimits>,
    #[serde(default)]
    pub(super) subjects: BTreeMap<String, RawSchedulingLimits>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawSchedulingLimits {
    pub(super) maximum_queued_builds: usize,
    pub(super) maximum_active_builds: usize,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct BackendConfig {
    pub(super) permit_wait_seconds: Option<u64>,
    pub(super) local: Option<RawLocalBackendConfig>,
    pub(super) nomad_callback: Option<RawNomadCallbackConfig>,
    #[serde(default)]
    pub(super) ssh: Vec<RawSshConfig>,
    #[serde(default)]
    pub(super) nomad: Vec<RawNomadConfig>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawLocalBackendConfig {
    #[serde(default)]
    pub(super) trivial_only: bool,
    pub(super) name: String,
    pub(super) system: String,
    #[serde(default)]
    pub(super) supported_features: Vec<String>,
    pub(super) maximum_concurrent_builds: usize,
    pub(super) selection_priority: Option<u32>,
}

#[derive(Default, Deserialize)]
pub(super) struct RawSshConfig {
    pub(super) input_source: Option<InputSource>,
    pub(super) input_substitution_timeout_seconds: Option<u64>,
    pub(super) system: Option<String>,
    pub(super) supported_features: Option<Vec<String>>,
    pub(super) maximum_concurrent_builds: Option<usize>,
    pub(super) maximum_connections: Option<usize>,
    pub(super) selection_priority: Option<u32>,
    pub(super) ready_check_interval_seconds: Option<u64>,
    pub(super) unavailable_check_interval_seconds: Option<u64>,
    pub(super) check_timeout_seconds: Option<u64>,
    pub(super) ssh_user: Option<String>,
    pub(super) identity_file: Option<PathBuf>,
    pub(super) known_hosts_file: Option<PathBuf>,
    pub(super) ssh_program: Option<PathBuf>,
    #[serde(flatten)]
    pub(super) backends: BTreeMap<String, RawSshBackendConfig>,
}

#[derive(Deserialize)]
pub(super) struct RawSshBackendConfig {
    pub(super) input_source: Option<InputSource>,
    pub(super) input_substitution_timeout_seconds: Option<u64>,
    pub(super) source: String,
    pub(super) region: Option<String>,
    pub(super) address: Option<Ec2Address>,
    pub(super) tags: Option<BTreeMap<String, String>>,
    pub(super) credentials: Option<Ec2CredentialsConfig>,
    pub(super) system: Option<String>,
    pub(super) supported_features: Option<Vec<String>>,
    pub(super) maximum_concurrent_builds: Option<usize>,
    pub(super) maximum_connections: Option<usize>,
    pub(super) selection_priority: Option<u32>,
    pub(super) ready_check_interval_seconds: Option<u64>,
    pub(super) unavailable_check_interval_seconds: Option<u64>,
    pub(super) check_timeout_seconds: Option<u64>,
    pub(super) ssh_user: Option<String>,
    pub(super) identity_file: Option<PathBuf>,
    pub(super) known_hosts_file: Option<PathBuf>,
    pub(super) ssh_program: Option<PathBuf>,
    pub(super) endpoint: Option<String>,
    pub(super) service: Option<String>,
    pub(super) datacenter: Option<String>,
    pub(super) required_tags: Option<Vec<String>>,
    pub(super) passing_only: Option<bool>,
    pub(super) refresh_interval_seconds: Option<u64>,
    pub(super) request_timeout_seconds: Option<u64>,
    pub(super) token_file: Option<PathBuf>,
    pub(super) ca_certificate_file: Option<PathBuf>,
    #[serde(flatten)]
    pub(super) hosts: BTreeMap<String, RawSshHostConfig>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawSshHostConfig {
    pub(super) input_source: Option<InputSource>,
    pub(super) input_substitution_timeout_seconds: Option<u64>,
    pub(super) address: String,
    pub(super) port: Option<u16>,
    pub(super) system: Option<String>,
    pub(super) supported_features: Option<Vec<String>>,
    pub(super) maximum_concurrent_builds: Option<usize>,
    pub(super) maximum_connections: Option<usize>,
    pub(super) selection_priority: Option<u32>,
    pub(super) ready_check_interval_seconds: Option<u64>,
    pub(super) unavailable_check_interval_seconds: Option<u64>,
    pub(super) check_timeout_seconds: Option<u64>,
    pub(super) ssh_user: Option<String>,
    pub(super) identity_file: Option<PathBuf>,
    pub(super) known_hosts_file: Option<PathBuf>,
    pub(super) ssh_program: Option<PathBuf>,
}

#[derive(Clone, Default, Deserialize)]
pub(super) struct RawNomadConfig {
    pub(super) input_source: Option<InputSource>,
    pub(super) input_substitution_timeout_seconds: Option<u64>,
    pub(super) system: Option<String>,
    pub(super) supported_features: Option<Vec<String>>,
    pub(super) maximum_concurrent_builds: Option<usize>,
    pub(super) selection_priority: Option<u32>,
    pub(super) max_retries: Option<usize>,
    pub(super) endpoint: Option<String>,
    pub(super) namespace: Option<String>,
    pub(super) node_pool: Option<String>,
    pub(super) token_file: Option<PathBuf>,
    pub(super) ca_certificate_file: Option<PathBuf>,
    pub(super) client_certificate_file: Option<PathBuf>,
    pub(super) client_key_file: Option<PathBuf>,
    pub(super) driver: Option<String>,
    pub(super) driver_config: Option<toml::Table>,
    pub(super) resources: Option<RawNomadResources>,
    pub(super) priority: Option<RawNomadPriority>,
    pub(super) resource_profiles: Option<Vec<RawNomadResourceProfile>>,
    pub(super) job_name_scope: Option<String>,
    pub(super) poll_interval_seconds: Option<u64>,
    pub(super) runtime_limit_seconds: Option<u64>,
    pub(super) cleanup_timeout_seconds: Option<u64>,
    pub(super) constraints: Option<Vec<RawNomadConstraint>>,
    pub(super) transfer_endpoint: Option<String>,
    pub(super) transfer_compression: Option<crate::nomad::transfer_codec::TransferCompression>,
    pub(super) callback_connect: Option<RawNomadCallbackConnect>,
    pub(super) transfer_authentication: Option<RawNomadTransferAuthentication>,
    pub(super) store: Option<RawNomadStoreConfig>,
    pub(super) transfer_limits: Option<RawNomadTransferLimits>,
    pub(super) prestart: Option<RawNomadPrestartConfig>,
    pub(super) environment: Option<BTreeMap<String, String>>,
    pub(super) sidecars: Option<Vec<RawNomadSidecar>>,
    pub(super) completion_hook: Option<NomadCompletionHook>,
    pub(super) workload_identities: Option<Vec<NomadWorkloadIdentity>>,
    #[serde(flatten)]
    pub(super) backends: BTreeMap<String, RawNomadBackendConfig>,
}

#[derive(Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawNomadBackendConfig {
    pub(super) input_source: Option<InputSource>,
    pub(super) input_substitution_timeout_seconds: Option<u64>,
    pub(super) shared_node_store: Option<bool>,
    pub(super) speculative_placement_timeout_seconds: Option<u64>,
    pub(super) system: Option<String>,
    pub(super) supported_features: Option<Vec<String>>,
    pub(super) maximum_concurrent_builds: Option<usize>,
    pub(super) selection_priority: Option<u32>,
    pub(super) max_retries: Option<usize>,
    pub(super) endpoint: Option<String>,
    pub(super) namespace: Option<String>,
    pub(super) node_pool: Option<String>,
    pub(super) token_file: Option<PathBuf>,
    pub(super) ca_certificate_file: Option<PathBuf>,
    pub(super) client_certificate_file: Option<PathBuf>,
    pub(super) client_key_file: Option<PathBuf>,
    pub(super) driver: Option<String>,
    pub(super) driver_config: Option<toml::Table>,
    pub(super) resources: Option<RawNomadResources>,
    pub(super) priority: Option<RawNomadPriority>,
    pub(super) resource_profiles: Option<Vec<RawNomadResourceProfile>>,
    pub(super) job_name_scope: Option<String>,
    pub(super) poll_interval_seconds: Option<u64>,
    pub(super) runtime_limit_seconds: Option<u64>,
    pub(super) cleanup_timeout_seconds: Option<u64>,
    pub(super) constraints: Option<Vec<RawNomadConstraint>>,
    pub(super) transfer_endpoint: Option<String>,
    pub(super) transfer_compression: Option<crate::nomad::transfer_codec::TransferCompression>,
    pub(super) callback_connect: Option<RawNomadCallbackConnect>,
    pub(super) transfer_authentication: Option<RawNomadTransferAuthentication>,
    pub(super) store: Option<RawNomadStoreConfig>,
    pub(super) transfer_limits: Option<RawNomadTransferLimits>,
    pub(super) prestart: Option<RawNomadPrestartConfig>,
    pub(super) environment: Option<BTreeMap<String, String>>,
    pub(super) sidecars: Option<Vec<RawNomadSidecar>>,
    pub(super) completion_hook: Option<NomadCompletionHook>,
    pub(super) workload_identities: Option<Vec<NomadWorkloadIdentity>>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawNomadSidecar {
    pub(super) name: String,
    pub(super) driver: String,
    pub(super) driver_config: toml::Table,
    pub(super) resources: RawNomadResources,
    pub(super) kill_timeout_seconds: u64,
    #[serde(default)]
    pub(super) environment: BTreeMap<String, String>,
    #[serde(default)]
    pub(super) templates: Vec<RawNomadTaskTemplate>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawNomadTaskTemplate {
    pub(super) destination: String,
    pub(super) data: String,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawNomadCallbackConnect {
    pub(super) source_service: String,
    pub(super) destination_service: String,
    pub(super) local_bind_port: u16,
    pub(super) sidecar_image: Option<String>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawNomadConstraint {
    pub(super) attribute: String,
    pub(super) operator: String,
    pub(super) value: String,
}

#[derive(Clone, Deserialize)]
#[serde(tag = "mode", rename_all = "kebab-case", deny_unknown_fields)]
pub(super) enum RawNomadTransferAuthentication {
    WorkloadIdentity {
        issuer: Option<String>,
        #[serde(default)]
        verify_issuer: bool,
        jwks_url: String,
        audience: String,
        ca_certificate_file: Option<PathBuf>,
    },
    Hmac {
        key_id: String,
        secret_file: PathBuf,
    },
}

#[derive(Clone, Deserialize)]
#[serde(tag = "mode", rename_all = "kebab-case", deny_unknown_fields)]
pub(super) enum RawNomadStoreConfig {
    Daemon { uri: String },
}

#[derive(Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawNomadTransferLimits {
    pub(super) maximum_manifest_paths: Option<usize>,
    pub(super) maximum_manifest_bytes: Option<u64>,
    pub(super) maximum_input_nar_bytes: Option<u64>,
    pub(super) maximum_total_input_bytes: Option<u64>,
    pub(super) maximum_output_nar_bytes: Option<u64>,
    pub(super) maximum_total_output_bytes: Option<u64>,
    pub(super) maximum_frame_metadata_bytes: Option<usize>,
    pub(super) stream_buffer_bytes: Option<usize>,
    pub(super) maximum_live_log_chunk_bytes: Option<usize>,
    pub(super) live_log_queue_bytes: Option<usize>,
    pub(super) transfer_idle_timeout_seconds: Option<u64>,
    pub(super) setup_timeout_seconds: Option<u64>,
    pub(super) output_collection_timeout_seconds: Option<u64>,
    pub(super) maximum_connection_lifetime_seconds: Option<u64>,
    pub(super) authentication_lifetime_seconds: Option<u64>,
    pub(super) clock_skew_seconds: Option<u64>,
    pub(super) nonce_retention_seconds: Option<u64>,
    pub(super) reconnect_timeout_seconds: Option<u64>,
    pub(super) maximum_diagnostic_bytes: Option<usize>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawNomadPrestartConfig {
    pub(super) driver: String,
    #[serde(default)]
    pub(super) driver_config: toml::Table,
    pub(super) resources: RawNomadResources,
    pub(super) timeout_seconds: u64,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawNomadResources {
    pub(super) cpu_mhz: u64,
    pub(super) memory_mb: u64,
    pub(super) memory_max_mb: Option<u64>,
    pub(super) disk_mb: u64,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawNomadPriority {
    pub(super) minimum: u8,
    pub(super) default: u8,
    pub(super) maximum: u8,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawNomadResourceProfile {
    pub(super) name: String,
    pub(super) required_feature: String,
    pub(super) cpu_mhz: u64,
    pub(super) memory_mb: u64,
    pub(super) memory_max_mb: Option<u64>,
    pub(super) disk_mb: u64,
    pub(super) priority_minimum: u8,
    pub(super) priority_default: u8,
    pub(super) priority_maximum: u8,
    #[serde(default)]
    pub(super) constraints: Vec<RawNomadConstraint>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawCredentialMapping {
    pub(super) audit_subject: Option<String>,
    pub(super) quota_subject: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct OutputHookSection {
    pub(super) executable: PathBuf,
    #[serde(default)]
    pub(super) arguments: Vec<String>,
    pub(super) timeout_seconds: Option<u64>,
    pub(super) maximum_input_bytes: Option<usize>,
}
