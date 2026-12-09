use super::*;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NomadCallbackConfig {
    pub(super) bind: SocketAddr,
    pub(super) public_url: String,
    pub(super) maximum_connections: usize,
    pub(super) maximum_header_bytes: usize,
    pub(super) maximum_body_bytes: usize,
    pub(super) authentication_request_timeout: Duration,
    pub(super) shutdown_drain_timeout: Duration,
    pub(super) maximum_jwks_bytes: usize,
    pub(super) maximum_retained_nonces: usize,
}

impl NomadCallbackConfig {
    pub fn bind(&self) -> SocketAddr {
        self.bind
    }

    pub fn public_url(&self) -> &str {
        &self.public_url
    }

    pub fn maximum_connections(&self) -> usize {
        self.maximum_connections
    }

    pub fn maximum_header_bytes(&self) -> usize {
        self.maximum_header_bytes
    }

    pub fn maximum_body_bytes(&self) -> usize {
        self.maximum_body_bytes
    }

    pub fn authentication_request_timeout(&self) -> Duration {
        self.authentication_request_timeout
    }

    pub fn shutdown_drain_timeout(&self) -> Duration {
        self.shutdown_drain_timeout
    }

    pub fn maximum_jwks_bytes(&self) -> usize {
        self.maximum_jwks_bytes
    }

    pub fn maximum_retained_nonces(&self) -> usize {
        self.maximum_retained_nonces
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CredentialMapping {
    pub audit_subject: Option<String>,
    pub quota_subject: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SchedulingLimits {
    pub(super) maximum_queued_builds: usize,
    pub(super) maximum_active_builds: usize,
}

impl SchedulingLimits {
    pub fn new(maximum_queued_builds: usize, maximum_active_builds: usize) -> io::Result<Self> {
        if maximum_queued_builds == 0
            || maximum_queued_builds > MAXIMUM_SCHEDULING_BUILDS
            || maximum_active_builds == 0
            || maximum_active_builds > MAXIMUM_SCHEDULING_BUILDS
        {
            return Err(invalid("scheduling limits are invalid"));
        }
        Ok(Self {
            maximum_queued_builds,
            maximum_active_builds,
        })
    }

    pub fn maximum_queued_builds(self) -> usize {
        self.maximum_queued_builds
    }

    pub fn maximum_active_builds(self) -> usize {
        self.maximum_active_builds
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LocalBackendConfig {
    pub(super) trivial_only: bool,
    pub(super) target: BackendTarget,
    pub(super) maximum_concurrent_builds: usize,
}

impl LocalBackendConfig {
    pub fn trivial_only(&self) -> bool {
        self.trivial_only
    }

    pub fn target(&self) -> &BackendTarget {
        &self.target
    }

    pub fn maximum_concurrent_builds(&self) -> usize {
        self.maximum_concurrent_builds
    }
}

/// Controls only the byte source for admitted worker inputs.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum InputSource {
    #[default]
    Gateway,
    Substituters,
}

impl InputSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Gateway => "gateway",
            Self::Substituters => "substituters",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StaticSshBackendConfig {
    pub(super) input_source: InputSource,
    pub(super) input_substitution_timeout: Duration,
    pub(super) maximum_connections: usize,
    pub(super) target: BackendTarget,
    pub(super) maximum_concurrent_builds: usize,
    pub(super) ready_check_interval: Duration,
    pub(super) unavailable_check_interval: Duration,
    pub(super) check_timeout: Duration,
    pub(super) destination: String,
    pub(super) port: u16,
    pub(super) identity_file: PathBuf,
    pub(super) known_hosts_file: PathBuf,
    pub(super) ssh_program: PathBuf,
}

impl StaticSshBackendConfig {
    pub fn input_source(&self) -> InputSource {
        self.input_source
    }

    pub fn input_substitution_timeout(&self) -> Duration {
        self.input_substitution_timeout
    }

    pub fn maximum_connections(&self) -> usize {
        self.maximum_connections
    }

    pub(crate) fn validate_transport_files(&self) -> io::Result<()> {
        super::helpers::validate_identity_file(&self.identity_file)?;
        super::helpers::validate_known_hosts_file(&self.known_hosts_file)
    }

    pub(crate) fn discovered(
        target: BackendTarget,
        maximum_concurrent_builds: usize,
        destination: String,
        port: u16,
        discovery: &StaticSshConsulConfig,
    ) -> Self {
        Self {
            input_source: discovery.input_source,
            input_substitution_timeout: discovery.input_substitution_timeout,
            target,
            maximum_concurrent_builds,
            maximum_connections: discovery.maximum_connections,
            ready_check_interval: Duration::from_secs(300),
            unavailable_check_interval: Duration::from_secs(60),
            check_timeout: Duration::from_secs(10),
            destination,
            port,
            identity_file: discovery.identity_file.clone(),
            known_hosts_file: discovery.known_hosts_file.clone(),
            ssh_program: discovery.ssh_program.clone(),
        }
    }

    pub fn target(&self) -> &BackendTarget {
        &self.target
    }

    pub fn maximum_concurrent_builds(&self) -> usize {
        self.maximum_concurrent_builds
    }

    pub fn ready_check_interval(&self) -> Duration {
        self.ready_check_interval
    }

    pub fn unavailable_check_interval(&self) -> Duration {
        self.unavailable_check_interval
    }

    pub fn check_timeout(&self) -> Duration {
        self.check_timeout
    }

    pub fn destination(&self) -> &str {
        &self.destination
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn identity_file(&self) -> &Path {
        &self.identity_file
    }

    pub fn known_hosts_file(&self) -> &Path {
        &self.known_hosts_file
    }

    pub fn ssh_program(&self) -> &Path {
        &self.ssh_program
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum Ec2Address {
    #[default]
    PrivateIp,
    PublicIp,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Ec2CredentialsConfig {
    pub access_key_id_file: PathBuf,
    pub secret_access_key_file: PathBuf,
    pub session_token_file: Option<PathBuf>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StaticSshEc2Config {
    pub(crate) template: StaticSshBackendConfig,
    pub(crate) ssh_user: String,
    pub(crate) region: String,
    pub(crate) address: Ec2Address,
    pub(crate) tags: BTreeMap<String, String>,
    pub(crate) credentials: Option<Ec2CredentialsConfig>,
    pub(crate) refresh_interval: Duration,
    pub(crate) request_timeout: Duration,
}

impl StaticSshEc2Config {
    pub(crate) fn member(
        &self,
        instance_id: &str,
        address: std::net::IpAddr,
    ) -> io::Result<StaticSshBackendConfig> {
        let mut member = self.template.clone();
        member.target = BackendTarget::new(
            &format!(
                "{}-{}-{}",
                self.template.target.name(),
                instance_id,
                address.to_string().replace(':', "-")
            ),
            BackendKind::StaticSsh,
            self.template.target.system(),
            self.template.target.features(),
        )?
        .with_selection_priority(self.template.target.selection_priority())?;
        member.destination = format!("{}@{address}", self.ssh_user);
        Ok(member)
    }

    pub fn region(&self) -> &str {
        &self.region
    }

    pub fn address(&self) -> Ec2Address {
        self.address
    }

    pub fn tags(&self) -> &BTreeMap<String, String> {
        &self.tags
    }

    pub fn credentials(&self) -> Option<&Ec2CredentialsConfig> {
        self.credentials.as_ref()
    }

    pub fn refresh_interval(&self) -> Duration {
        self.refresh_interval
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StaticSshConsulConfig {
    pub(super) input_source: InputSource,
    pub(super) input_substitution_timeout: Duration,
    pub(super) maximum_connections: usize,
    pub(super) name: String,
    pub(super) system: String,
    pub(super) supported_features: Vec<String>,
    pub(super) maximum_concurrent_builds_per_instance: usize,
    pub(super) selection_priority: u32,
    pub(super) endpoint: String,
    pub(super) service: String,
    pub(super) datacenter: Option<String>,
    pub(super) required_tags: Vec<String>,
    pub(super) passing_only: bool,
    pub(super) refresh_interval: Duration,
    pub(super) request_timeout: Duration,
    pub(super) token_file: Option<PathBuf>,
    pub(super) ca_certificate_file: Option<PathBuf>,
    pub(super) ssh_user: String,
    pub(super) identity_file: PathBuf,
    pub(super) known_hosts_file: PathBuf,
    pub(super) ssh_program: PathBuf,
}

impl StaticSshConsulConfig {
    pub fn input_source(&self) -> InputSource {
        self.input_source
    }

    pub fn input_substitution_timeout(&self) -> Duration {
        self.input_substitution_timeout
    }

    pub fn maximum_connections(&self) -> usize {
        self.maximum_connections
    }
    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn system(&self) -> &str {
        &self.system
    }
    pub fn supported_features(&self) -> &[String] {
        &self.supported_features
    }
    pub fn maximum_concurrent_builds_per_instance(&self) -> usize {
        self.maximum_concurrent_builds_per_instance
    }
    pub fn selection_priority(&self) -> u32 {
        self.selection_priority
    }
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }
    pub fn service(&self) -> &str {
        &self.service
    }
    pub fn datacenter(&self) -> Option<&str> {
        self.datacenter.as_deref()
    }
    pub fn required_tags(&self) -> &[String] {
        &self.required_tags
    }
    pub fn passing_only(&self) -> bool {
        self.passing_only
    }
    pub fn refresh_interval(&self) -> Duration {
        self.refresh_interval
    }
    pub fn request_timeout(&self) -> Duration {
        self.request_timeout
    }
    pub fn token_file(&self) -> Option<&Path> {
        self.token_file.as_deref()
    }
    pub fn ca_certificate_file(&self) -> Option<&Path> {
        self.ca_certificate_file.as_deref()
    }
    pub fn ssh_user(&self) -> &str {
        &self.ssh_user
    }
    pub fn identity_file(&self) -> &Path {
        &self.identity_file
    }
    pub fn known_hosts_file(&self) -> &Path {
        &self.known_hosts_file
    }
    pub fn ssh_program(&self) -> &Path {
        &self.ssh_program
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NomadResources {
    pub(super) cpu_mhz: u64,
    pub(super) memory_mb: u64,
    pub(super) memory_max_mb: Option<u64>,
    pub(super) disk_mb: u64,
}

impl NomadResources {
    pub fn cpu_mhz(self) -> u64 {
        self.cpu_mhz
    }

    pub fn memory_mb(self) -> u64 {
        self.memory_mb
    }

    pub fn memory_max_mb(self) -> Option<u64> {
        self.memory_max_mb
    }

    pub fn disk_mb(self) -> u64 {
        self.disk_mb
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NomadPriority {
    pub(super) minimum: u8,
    pub(super) default: u8,
    pub(super) maximum: u8,
}

impl NomadPriority {
    pub fn minimum(self) -> u8 {
        self.minimum
    }

    pub fn default(self) -> u8 {
        self.default
    }

    pub fn maximum(self) -> u8 {
        self.maximum
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NomadResourceProfile {
    pub(super) name: String,
    pub(super) required_feature: String,
    pub(super) resources: NomadResources,
    pub(super) priority: NomadPriority,
    pub(super) constraints: Vec<NomadConstraint>,
}

impl NomadResourceProfile {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn required_feature(&self) -> &str {
        &self.required_feature
    }

    pub fn resources(&self) -> NomadResources {
        self.resources
    }

    pub fn priority(&self) -> NomadPriority {
        self.priority
    }

    pub fn constraints(&self) -> &[NomadConstraint] {
        &self.constraints
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SelectedNomadResourceProfile<'a> {
    name: &'a str,
    resources: NomadResources,
    priority: NomadPriority,
    constraints: &'a [NomadConstraint],
}

impl<'a> SelectedNomadResourceProfile<'a> {
    pub fn name(&self) -> &'a str {
        self.name
    }

    pub fn resources(&self) -> NomadResources {
        self.resources
    }

    pub fn priority(&self) -> NomadPriority {
        self.priority
    }

    pub fn constraints(&self) -> &'a [NomadConstraint] {
        self.constraints
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NomadResourceProfileSelectionError;

impl std::fmt::Display for NomadResourceProfileSelectionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Nomad resource profile selection is ambiguous")
    }
}

impl std::error::Error for NomadResourceProfileSelectionError {}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum NomadTransferAuthentication {
    WorkloadIdentity {
        issuer: Option<String>,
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

impl NomadTransferAuthentication {
    pub fn mode(&self) -> &'static str {
        match self {
            Self::WorkloadIdentity { .. } => "workload-identity",
            Self::Hmac { .. } => "hmac",
        }
    }

    pub fn issuer(&self) -> Option<&str> {
        match self {
            Self::WorkloadIdentity { issuer, .. } => issuer.as_deref(),
            Self::Hmac { .. } => None,
        }
    }

    pub fn verify_issuer(&self) -> bool {
        match self {
            Self::WorkloadIdentity { verify_issuer, .. } => *verify_issuer,
            Self::Hmac { .. } => false,
        }
    }

    pub fn jwks_url(&self) -> Option<&str> {
        match self {
            Self::WorkloadIdentity { jwks_url, .. } => Some(jwks_url),
            Self::Hmac { .. } => None,
        }
    }

    pub fn audience(&self) -> Option<&str> {
        match self {
            Self::WorkloadIdentity { audience, .. } => Some(audience),
            Self::Hmac { .. } => None,
        }
    }

    pub fn ca_certificate_file(&self) -> Option<&Path> {
        match self {
            Self::WorkloadIdentity {
                ca_certificate_file,
                ..
            } => ca_certificate_file.as_deref(),
            Self::Hmac { .. } => None,
        }
    }

    pub fn key_id(&self) -> Option<&str> {
        match self {
            Self::WorkloadIdentity { .. } => None,
            Self::Hmac { key_id, .. } => Some(key_id),
        }
    }

    pub fn secret_file(&self) -> Option<&Path> {
        match self {
            Self::WorkloadIdentity { .. } => None,
            Self::Hmac { secret_file, .. } => Some(secret_file),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NomadStoreConfig {
    pub(super) uri: String,
}

impl NomadStoreConfig {
    pub fn mode(&self) -> &'static str {
        "daemon"
    }

    pub fn uri(&self) -> &str {
        &self.uri
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NomadTransferLimits {
    pub(super) maximum_manifest_paths: usize,
    pub(super) maximum_manifest_bytes: u64,
    pub(super) maximum_input_nar_bytes: u64,
    pub(super) maximum_total_input_bytes: u64,
    pub(super) maximum_output_nar_bytes: u64,
    pub(super) maximum_total_output_bytes: u64,
    pub(super) maximum_frame_metadata_bytes: usize,
    pub(super) stream_buffer_bytes: usize,
    pub(super) maximum_live_log_chunk_bytes: usize,
    pub(super) live_log_queue_bytes: usize,
    pub(super) transfer_idle_timeout: Duration,
    pub(super) setup_timeout: Duration,
    pub(super) output_collection_timeout: Duration,
    pub(super) maximum_connection_lifetime: Duration,
    pub(super) authentication_lifetime: Duration,
    pub(super) clock_skew: Duration,
    pub(super) nonce_retention: Duration,
    pub(super) reconnect_timeout: Duration,
    pub(super) maximum_diagnostic_bytes: usize,
}

impl NomadTransferLimits {
    pub fn maximum_manifest_paths(self) -> usize {
        self.maximum_manifest_paths
    }

    pub fn maximum_manifest_bytes(self) -> u64 {
        self.maximum_manifest_bytes
    }

    pub fn maximum_input_nar_bytes(self) -> u64 {
        self.maximum_input_nar_bytes
    }

    pub fn maximum_total_input_bytes(self) -> u64 {
        self.maximum_total_input_bytes
    }

    pub fn maximum_output_nar_bytes(self) -> u64 {
        self.maximum_output_nar_bytes
    }

    pub fn maximum_total_output_bytes(self) -> u64 {
        self.maximum_total_output_bytes
    }

    pub fn maximum_frame_metadata_bytes(self) -> usize {
        self.maximum_frame_metadata_bytes
    }

    pub fn stream_buffer_bytes(self) -> usize {
        self.stream_buffer_bytes
    }

    pub fn maximum_live_log_chunk_bytes(self) -> usize {
        self.maximum_live_log_chunk_bytes
    }

    pub fn live_log_queue_bytes(self) -> usize {
        self.live_log_queue_bytes
    }

    pub fn transfer_idle_timeout(self) -> Duration {
        self.transfer_idle_timeout
    }

    pub fn setup_timeout(self) -> Duration {
        self.setup_timeout
    }

    pub fn output_collection_timeout(self) -> Duration {
        self.output_collection_timeout
    }

    pub fn maximum_connection_lifetime(self) -> Duration {
        self.maximum_connection_lifetime
    }

    pub fn authentication_lifetime(self) -> Duration {
        self.authentication_lifetime
    }

    pub fn clock_skew(self) -> Duration {
        self.clock_skew
    }

    pub fn nonce_retention(self) -> Duration {
        self.nonce_retention
    }

    pub fn reconnect_timeout(self) -> Duration {
        self.reconnect_timeout
    }

    pub fn maximum_diagnostic_bytes(self) -> usize {
        self.maximum_diagnostic_bytes
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct NomadPrestartConfig {
    pub(super) driver: String,
    pub(super) driver_config: serde_json::Map<String, serde_json::Value>,
    pub(super) resources: NomadResources,
    pub(super) timeout: Duration,
}

impl NomadPrestartConfig {
    pub fn driver(&self) -> &str {
        &self.driver
    }

    pub fn driver_config(&self) -> &serde_json::Map<String, serde_json::Value> {
        &self.driver_config
    }

    pub fn resources(&self) -> NomadResources {
        self.resources
    }

    pub fn timeout(&self) -> Duration {
        self.timeout
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NomadConstraint {
    pub(super) attribute: String,
    pub(super) operator: String,
    pub(super) value: String,
}

impl NomadConstraint {
    pub fn attribute(&self) -> &str {
        &self.attribute
    }

    pub fn operator(&self) -> &str {
        &self.operator
    }

    pub fn value(&self) -> &str {
        &self.value
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NomadCallbackConnect {
    pub(super) source_service: String,
    pub(super) destination_service: String,
    pub(super) local_bind_port: u16,
    pub(super) sidecar_image: Option<String>,
}

impl NomadCallbackConnect {
    pub fn source_service(&self) -> &str {
        &self.source_service
    }

    pub fn destination_service(&self) -> &str {
        &self.destination_service
    }

    pub fn local_bind_port(&self) -> u16 {
        self.local_bind_port
    }

    pub fn sidecar_image(&self) -> Option<&str> {
        self.sidecar_image.as_deref()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct NomadSidecar {
    pub(crate) name: String,
    pub(crate) driver: String,
    pub(crate) driver_config: serde_json::Map<String, serde_json::Value>,
    pub(crate) resources: NomadResources,
    pub(crate) kill_timeout: Duration,
    pub(crate) environment: BTreeMap<String, String>,
    pub(crate) templates: Vec<NomadTaskTemplate>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NomadTaskTemplate {
    pub(crate) destination: String,
    pub(crate) data: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum CompletionFailurePolicy {
    Continue,
    Fail,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct NomadCompletionHook {
    pub command: Vec<String>,
    #[serde(default = "completion_timeout_seconds")]
    pub timeout_seconds: u64,
    pub failure_policy: CompletionFailurePolicy,
}

fn completion_timeout_seconds() -> u64 {
    10
}

impl NomadCompletionHook {
    pub fn validate(&self, idle_timeout: Duration) -> io::Result<()> {
        if self.command.is_empty()
            || self.command.len() > 64
            || self.command[0].is_empty()
            || self.command.iter().any(|argument| argument.contains('\0'))
            || self.command.iter().map(String::len).sum::<usize>() > 16 * 1024
            || !(1..=300).contains(&self.timeout_seconds)
            || Duration::from_secs(self.timeout_seconds) >= idle_timeout
        {
            return Err(invalid("Nomad completion hook is invalid"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct NomadWorkloadIdentity {
    pub name: String,
    pub audiences: Vec<String>,
    pub ttl_seconds: u64,
    pub env: bool,
    pub file: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct NomadBackendConfig {
    pub(super) producer_affinity_priority: bool,
    pub(super) input_source: InputSource,
    pub(super) input_substitution_timeout: Duration,
    pub(super) shared_node_store: bool,
    pub(super) speculative_placement_timeout: Duration,
    pub(super) target: BackendTarget,
    pub(super) maximum_concurrent_builds: usize,
    pub(super) max_retries: usize,
    pub(super) endpoint: String,
    pub(super) namespace: String,
    pub(super) node_pool: String,
    pub(super) token_file: Option<PathBuf>,
    pub(super) ca_certificate_file: Option<PathBuf>,
    pub(super) client_certificate_file: Option<PathBuf>,
    pub(super) client_key_file: Option<PathBuf>,
    pub(super) driver: String,
    pub(super) driver_config: serde_json::Map<String, serde_json::Value>,
    pub(super) resources: NomadResources,
    pub(super) priority: NomadPriority,
    pub(super) resource_profiles: Vec<NomadResourceProfile>,
    pub(super) job_name_scope: String,
    pub(super) poll_interval: Duration,
    pub(super) runtime_limit: Duration,
    pub(super) cleanup_timeout: Duration,
    pub(super) constraints: Vec<NomadConstraint>,
    pub(super) transfer_endpoint: String,
    pub(super) transfer_compression: crate::nomad::transfer_codec::TransferCompression,
    pub(super) callback_connect: Option<NomadCallbackConnect>,
    pub(super) transfer_authentication: NomadTransferAuthentication,
    pub(super) store: NomadStoreConfig,
    pub(super) transfer_limits: NomadTransferLimits,
    pub(super) prestart: Option<NomadPrestartConfig>,
    pub(super) environment: BTreeMap<String, String>,
    pub(super) sidecars: Vec<NomadSidecar>,
    pub(super) completion_hook: Option<NomadCompletionHook>,
    pub(super) workload_identities: Vec<NomadWorkloadIdentity>,
}

impl NomadBackendConfig {
    pub fn producer_affinity_priority(&self) -> bool {
        self.producer_affinity_priority
    }

    pub fn input_source(&self) -> InputSource {
        self.input_source
    }

    pub fn input_substitution_timeout(&self) -> Duration {
        self.input_substitution_timeout
    }

    pub fn shared_node_store(&self) -> bool {
        self.shared_node_store
    }

    pub fn speculative_placement_timeout(&self) -> Duration {
        self.speculative_placement_timeout
    }

    pub fn target(&self) -> &BackendTarget {
        &self.target
    }

    pub fn maximum_concurrent_builds(&self) -> usize {
        self.maximum_concurrent_builds
    }

    pub fn max_retries(&self) -> usize {
        self.max_retries
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    pub fn node_pool(&self) -> &str {
        &self.node_pool
    }

    pub fn token_file(&self) -> Option<&Path> {
        self.token_file.as_deref()
    }

    pub fn ca_certificate_file(&self) -> Option<&Path> {
        self.ca_certificate_file.as_deref()
    }

    pub fn client_certificate_file(&self) -> Option<&Path> {
        self.client_certificate_file.as_deref()
    }

    pub fn client_key_file(&self) -> Option<&Path> {
        self.client_key_file.as_deref()
    }

    pub fn driver(&self) -> &str {
        &self.driver
    }

    pub fn driver_config(&self) -> &serde_json::Map<String, serde_json::Value> {
        &self.driver_config
    }

    pub fn resources(&self) -> NomadResources {
        self.resources
    }

    pub fn priority(&self) -> NomadPriority {
        self.priority
    }

    pub fn resource_profiles(&self) -> &[NomadResourceProfile] {
        &self.resource_profiles
    }

    pub fn select_resource_profile<'a, S: AsRef<str>>(
        &'a self,
        required_features: &[S],
    ) -> Result<SelectedNomadResourceProfile<'a>, NomadResourceProfileSelectionError> {
        let mut selected = None;
        for profile in &self.resource_profiles {
            let matched = required_features
                .iter()
                .filter(|feature| feature.as_ref() == profile.required_feature())
                .count();
            if matched > 1 || (matched == 1 && selected.is_some()) {
                return Err(NomadResourceProfileSelectionError);
            }
            if matched == 1 {
                selected = Some(profile);
            }
        }
        Ok(match selected {
            Some(profile) => SelectedNomadResourceProfile {
                name: profile.name(),
                resources: profile.resources(),
                priority: profile.priority(),
                constraints: profile.constraints(),
            },
            None => SelectedNomadResourceProfile {
                name: "default",
                resources: self.resources,
                priority: self.priority,
                constraints: &[],
            },
        })
    }

    pub fn job_name_scope(&self) -> &str {
        &self.job_name_scope
    }

    pub fn poll_interval(&self) -> Duration {
        self.poll_interval
    }

    pub fn runtime_limit(&self) -> Duration {
        self.runtime_limit
    }

    pub fn cleanup_timeout(&self) -> Duration {
        self.cleanup_timeout
    }

    pub fn constraints(&self) -> &[NomadConstraint] {
        &self.constraints
    }

    pub fn transfer_compression(&self) -> crate::nomad::transfer_codec::TransferCompression {
        self.transfer_compression
    }

    pub fn transfer_endpoint(&self) -> &str {
        &self.transfer_endpoint
    }

    pub fn callback_connect(&self) -> Option<&NomadCallbackConnect> {
        self.callback_connect.as_ref()
    }

    pub fn transfer_authentication(&self) -> &NomadTransferAuthentication {
        &self.transfer_authentication
    }

    pub fn store(&self) -> &NomadStoreConfig {
        &self.store
    }

    pub fn transfer_limits(&self) -> NomadTransferLimits {
        self.transfer_limits
    }

    pub fn prestart(&self) -> Option<&NomadPrestartConfig> {
        self.prestart.as_ref()
    }

    pub fn environment(&self) -> &BTreeMap<String, String> {
        &self.environment
    }

    pub fn sidecars(&self) -> &[NomadSidecar] {
        &self.sidecars
    }

    pub fn completion_hook(&self) -> Option<&NomadCompletionHook> {
        self.completion_hook.as_ref()
    }

    pub fn workload_identities(&self) -> &[NomadWorkloadIdentity] {
        &self.workload_identities
    }
}

/// Controls output fetching at gateway and executors, independently of input preparation.
#[derive(Clone, Copy, Debug, Default, Deserialize, serde::Serialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum OutputSubstitution {
    #[default]
    ForceOn,
    Passthru,
    ForceOff,
}

impl OutputSubstitution {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ForceOn => "force_on",
            Self::Passthru => "passthru",
            Self::ForceOff => "force_off",
        }
    }
    pub fn worker_options(self) -> nix_worker_protocol::WorkerOptions {
        nix_worker_protocol::WorkerOptions {
            use_substitutes: self != Self::ForceOff,
            overrides: vec![
                (b"builders".to_vec(), Vec::new()),
                (b"post-build-hook".to_vec(), Vec::new()),
                (
                    b"always-allow-substitutes".to_vec(),
                    if self == Self::ForceOn {
                        b"true".to_vec()
                    } else {
                        b"false".to_vec()
                    },
                ),
            ],
            ..Default::default()
        }
    }

    pub fn allows_fetch(self, request: &crate::build::BuildRequest) -> io::Result<bool> {
        match self {
            Self::ForceOn => Ok(true),
            Self::Passthru => request.allow_substitutes(),
            Self::ForceOff => Ok(false),
        }
    }
}
