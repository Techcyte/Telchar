use super::*;

pub(super) fn validate_nomad_callback(
    raw: RawNomadCallbackConfig,
) -> io::Result<NomadCallbackConfig> {
    let bind = raw
        .bind
        .as_deref()
        .unwrap_or(DEFAULT_NOMAD_CALLBACK_BIND)
        .parse::<SocketAddr>()
        .map_err(|_| invalid("Nomad callback bind address is invalid"))?;
    let public_url = raw
        .public_url
        .unwrap_or_else(|| DEFAULT_NOMAD_CALLBACK_PUBLIC_URL.to_owned());
    if !valid_nomad_transfer_endpoint(&public_url) {
        return Err(invalid("Nomad callback public URL is invalid"));
    }
    let maximum_connections = raw
        .maximum_connections
        .unwrap_or(DEFAULT_NOMAD_CALLBACK_MAXIMUM_CONNECTIONS);
    let maximum_header_bytes = raw
        .maximum_header_bytes
        .unwrap_or(DEFAULT_NOMAD_CALLBACK_MAXIMUM_HEADER_BYTES);
    let maximum_body_bytes = raw
        .maximum_body_bytes
        .unwrap_or(DEFAULT_NOMAD_CALLBACK_MAXIMUM_BODY_BYTES);
    let authentication_request_timeout_seconds = raw
        .authentication_request_timeout_seconds
        .unwrap_or(DEFAULT_NOMAD_CALLBACK_AUTHENTICATION_REQUEST_TIMEOUT_SECONDS);
    let shutdown_drain_timeout_seconds = raw
        .shutdown_drain_timeout_seconds
        .unwrap_or(DEFAULT_NOMAD_CALLBACK_SHUTDOWN_DRAIN_TIMEOUT_SECONDS);
    let maximum_jwks_bytes = raw
        .maximum_jwks_bytes
        .unwrap_or(DEFAULT_NOMAD_CALLBACK_MAXIMUM_JWKS_BYTES);
    let maximum_retained_nonces = raw
        .maximum_retained_nonces
        .unwrap_or(DEFAULT_NOMAD_CALLBACK_MAXIMUM_RETAINED_NONCES);
    if maximum_connections == 0
        || maximum_connections > MAXIMUM_NOMAD_CALLBACK_CONNECTIONS
        || maximum_header_bytes == 0
        || maximum_header_bytes > MAXIMUM_NOMAD_CALLBACK_HEADER_BYTES
        || maximum_body_bytes == 0
        || maximum_body_bytes > MAXIMUM_NOMAD_CALLBACK_BODY_BYTES
        || authentication_request_timeout_seconds == 0
        || authentication_request_timeout_seconds > MAXIMUM_NOMAD_TRANSFER_TIMEOUT_SECONDS
        || shutdown_drain_timeout_seconds == 0
        || shutdown_drain_timeout_seconds > MAXIMUM_NOMAD_TRANSFER_TIMEOUT_SECONDS
        || maximum_jwks_bytes == 0
        || maximum_jwks_bytes > MAXIMUM_NOMAD_CALLBACK_BODY_BYTES
        || maximum_retained_nonces == 0
        || maximum_retained_nonces > MAXIMUM_NOMAD_CALLBACK_CONNECTIONS * 1024
    {
        return Err(invalid("Nomad callback service limits are invalid"));
    }
    Ok(NomadCallbackConfig {
        bind,
        public_url,
        maximum_connections,
        maximum_header_bytes,
        maximum_body_bytes,
        authentication_request_timeout: Duration::from_secs(authentication_request_timeout_seconds),
        shutdown_drain_timeout: Duration::from_secs(shutdown_drain_timeout_seconds),
        maximum_jwks_bytes,
        maximum_retained_nonces,
    })
}

pub(super) fn validate_mappings(
    raw: BTreeMap<String, RawCredentialMapping>,
) -> io::Result<BTreeMap<String, CredentialMapping>> {
    if raw.len() > MAXIMUM_CREDENTIAL_MAPPINGS {
        return Err(invalid("credential mapping count exceeds limit"));
    }
    raw.into_iter()
        .map(|(credential_id, mapping)| {
            if credential_id.is_empty()
                || credential_id.len() > MAXIMUM_CREDENTIAL_ID_BYTES
                || !(credential_id.starts_with("ssh-pubkey:")
                    || credential_id.starts_with("ssh-cert:"))
            {
                return Err(invalid("credential mapping ID is invalid"));
            }
            if credential_id == "ssh-pubkey:" || credential_id == "ssh-cert:" {
                return Err(invalid("credential mapping ID is invalid"));
            }
            let audit_subject = mapping
                .audit_subject
                .map(|value| validate_subject(value, "audit subject is invalid"))
                .transpose()?;
            let quota_subject = mapping
                .quota_subject
                .map(|value| validate_subject(value, "quota subject is invalid"))
                .transpose()?;
            if audit_subject.is_none() && quota_subject.is_none() {
                return Err(invalid("credential mapping is empty"));
            }
            Ok((
                credential_id,
                CredentialMapping {
                    audit_subject,
                    quota_subject,
                },
            ))
        })
        .collect()
}

pub(super) fn validate_scheduling_limits(raw: RawSchedulingLimits) -> io::Result<SchedulingLimits> {
    SchedulingLimits::new(raw.maximum_queued_builds, raw.maximum_active_builds)
}

pub(super) fn validate_local_backend(raw: RawLocalBackendConfig) -> io::Result<LocalBackendConfig> {
    validate_backend_capacity(raw.maximum_concurrent_builds)?;
    Ok(LocalBackendConfig {
        trivial_only: raw.trivial_only,
        target: BackendTarget::new(
            &raw.name,
            BackendKind::Local,
            &raw.system,
            &raw.supported_features,
        )?
        .with_selection_priority(raw.selection_priority.unwrap_or(1))?,
        maximum_concurrent_builds: raw.maximum_concurrent_builds,
    })
}

pub(super) fn validate_ssh_backends(
    raw: Vec<RawSshConfig>,
) -> io::Result<(
    Vec<StaticSshBackendConfig>,
    Vec<StaticSshConsulConfig>,
    Vec<StaticSshEc2Config>,
)> {
    let mut static_backends = Vec::new();
    let mut consul_sources = Vec::new();
    let mut ec2_sources = Vec::new();
    for group in raw {
        for (pool_name, pool) in group.backends {
            let name = validate_subject(pool_name, "SSH backend name is invalid")?;
            let system = pool
                .system
                .clone()
                .or_else(|| group.system.clone())
                .unwrap_or_else(|| "x86_64-linux".to_owned());
            let features = pool
                .supported_features
                .clone()
                .or_else(|| group.supported_features.clone())
                .unwrap_or_default();
            let capacity = pool
                .maximum_concurrent_builds
                .or(group.maximum_concurrent_builds)
                .unwrap_or(1);
            let input_source = pool.input_source.or(group.input_source).unwrap_or_default();
            let input_substitution_timeout = validate_input_substitution_timeout(
                pool.input_substitution_timeout_seconds
                    .or(group.input_substitution_timeout_seconds),
            )?;
            let maximum_connections = pool
                .maximum_connections
                .or(group.maximum_connections)
                .unwrap_or(2);
            validate_ssh_connections(maximum_connections)?;
            let selection_priority = pool
                .selection_priority
                .or(group.selection_priority)
                .unwrap_or(1);
            let ssh_user = pool
                .ssh_user
                .clone()
                .or_else(|| group.ssh_user.clone())
                .unwrap_or_else(|| "telchar".to_owned());
            let identity_file = pool
                .identity_file
                .clone()
                .or_else(|| group.identity_file.clone())
                .ok_or_else(|| invalid("SSH identity file is required"))?;
            let known_hosts_file = pool
                .known_hosts_file
                .clone()
                .or_else(|| group.known_hosts_file.clone())
                .ok_or_else(|| invalid("SSH known-hosts file is required"))?;
            let ssh_program = pool
                .ssh_program
                .clone()
                .or_else(|| group.ssh_program.clone())
                .unwrap_or_else(|| {
                    PathBuf::from(PACKAGED_SSH_PROGRAM.unwrap_or(SYSTEM_SSH_PROGRAM))
                });
            if pool.source != "ec2"
                && (pool.region.is_some()
                    || pool.address.is_some()
                    || pool.tags.is_some()
                    || pool.credentials.is_some())
            {
                return Err(invalid("EC2 fields require an EC2 discovery source"));
            }
            match pool.source.as_str() {
                "static" => {
                    if pool.hosts.is_empty() || pool.endpoint.is_some() || pool.service.is_some() {
                        return Err(invalid("static SSH backend inventory is invalid"));
                    }
                    for (host_name, host) in pool.hosts {
                        let backend_name = format!("{name}.{host_name}");
                        let host_system = host.system.unwrap_or_else(|| system.clone());
                        let host_features =
                            host.supported_features.unwrap_or_else(|| features.clone());
                        let host_capacity = host.maximum_concurrent_builds.unwrap_or(capacity);
                        let host_connections =
                            host.maximum_connections.unwrap_or(maximum_connections);
                        validate_ssh_connections(host_connections)?;
                        let host_selection_priority =
                            host.selection_priority.unwrap_or(selection_priority);
                        let host_user = host.ssh_user.unwrap_or_else(|| ssh_user.clone());
                        let host_identity =
                            host.identity_file.unwrap_or_else(|| identity_file.clone());
                        let host_known_hosts = host
                            .known_hosts_file
                            .unwrap_or_else(|| known_hosts_file.clone());
                        let host_program = host.ssh_program.unwrap_or_else(|| ssh_program.clone());
                        let ready = host
                            .ready_check_interval_seconds
                            .or(pool.ready_check_interval_seconds)
                            .or(group.ready_check_interval_seconds)
                            .unwrap_or(DEFAULT_STATIC_SSH_READY_CHECK_INTERVAL_SECONDS);
                        let unavailable = host
                            .unavailable_check_interval_seconds
                            .or(pool.unavailable_check_interval_seconds)
                            .or(group.unavailable_check_interval_seconds)
                            .unwrap_or(DEFAULT_STATIC_SSH_UNAVAILABLE_CHECK_INTERVAL_SECONDS);
                        let timeout = host
                            .check_timeout_seconds
                            .or(pool.check_timeout_seconds)
                            .or(group.check_timeout_seconds)
                            .unwrap_or(DEFAULT_STATIC_SSH_CHECK_TIMEOUT_SECONDS);
                        validate_ssh_leaf(
                            host_capacity,
                            ready,
                            unavailable,
                            timeout,
                            &host_identity,
                            &host_known_hosts,
                            &host_program,
                        )?;
                        let destination = format!("{host_user}@{}", host.address);
                        if !valid_ssh_destination(&destination) || host.port == Some(0) {
                            return Err(invalid("static SSH destination is invalid"));
                        }
                        static_backends.push(StaticSshBackendConfig {
                            input_source: host.input_source.unwrap_or(input_source),
                            input_substitution_timeout: validate_input_substitution_timeout(
                                host.input_substitution_timeout_seconds
                                    .or(Some(input_substitution_timeout.as_secs())),
                            )?,
                            target: BackendTarget::new(
                                &backend_name,
                                BackendKind::StaticSsh,
                                &host_system,
                                &host_features,
                            )?
                            .with_selection_priority(host_selection_priority)?,
                            maximum_concurrent_builds: host_capacity,
                            maximum_connections: host_connections,
                            ready_check_interval: Duration::from_secs(ready),
                            unavailable_check_interval: Duration::from_secs(unavailable),
                            check_timeout: Duration::from_secs(timeout),
                            destination,
                            port: host.port.unwrap_or(22),
                            identity_file: host_identity,
                            known_hosts_file: host_known_hosts,
                            ssh_program: host_program,
                        });
                    }
                }
                "consul" => {
                    if !pool.hosts.is_empty() {
                        return Err(invalid("Consul SSH backend cannot contain static hosts"));
                    }
                    let endpoint = pool
                        .endpoint
                        .ok_or_else(|| invalid("Consul SSH endpoint is required"))?;
                    let service = pool
                        .service
                        .ok_or_else(|| invalid("Consul SSH service is required"))?;
                    let required_tags = pool.required_tags.unwrap_or_default();
                    let refresh = pool.refresh_interval_seconds.unwrap_or(15);
                    let request_timeout = pool.request_timeout_seconds.unwrap_or(5);
                    validate_ssh_leaf(
                        capacity,
                        pool.ready_check_interval_seconds
                            .or(group.ready_check_interval_seconds)
                            .unwrap_or(DEFAULT_STATIC_SSH_READY_CHECK_INTERVAL_SECONDS),
                        pool.unavailable_check_interval_seconds
                            .or(group.unavailable_check_interval_seconds)
                            .unwrap_or(DEFAULT_STATIC_SSH_UNAVAILABLE_CHECK_INTERVAL_SECONDS),
                        pool.check_timeout_seconds
                            .or(group.check_timeout_seconds)
                            .unwrap_or(DEFAULT_STATIC_SSH_CHECK_TIMEOUT_SECONDS),
                        &identity_file,
                        &known_hosts_file,
                        &ssh_program,
                    )?;
                    if !valid_endpoint(&endpoint, &["http://", "https://"])
                        || required_tags.len() > MAXIMUM_STATIC_SSH_CONSUL_TAGS
                        || refresh == 0
                        || refresh > MAXIMUM_STATIC_SSH_CONSUL_REFRESH_SECONDS
                        || request_timeout == 0
                        || request_timeout > MAXIMUM_STATIC_SSH_CONSUL_REQUEST_TIMEOUT_SECONDS
                        || request_timeout > refresh
                    {
                        return Err(invalid("Consul SSH backend is invalid"));
                    }
                    consul_sources.push(StaticSshConsulConfig {
                        input_source,
                        input_substitution_timeout,
                        name,
                        system,
                        supported_features: features,
                        maximum_concurrent_builds_per_instance: capacity,
                        maximum_connections,
                        selection_priority,
                        endpoint,
                        service: validate_subject(service, "Consul SSH service is invalid")?,
                        datacenter: pool.datacenter,
                        required_tags,
                        passing_only: pool.passing_only.unwrap_or(true),
                        refresh_interval: Duration::from_secs(refresh),
                        request_timeout: Duration::from_secs(request_timeout),
                        token_file: pool.token_file,
                        ca_certificate_file: pool.ca_certificate_file,
                        ssh_user,
                        identity_file,
                        known_hosts_file,
                        ssh_program,
                    });
                }
                "ec2" => {
                    if name.len() > 192 {
                        return Err(invalid("EC2 pool name exceeds limit"));
                    }
                    if !pool.hosts.is_empty()
                        || pool.endpoint.is_some()
                        || pool.service.is_some()
                        || pool.datacenter.is_some()
                        || pool.required_tags.is_some()
                        || pool.passing_only.is_some()
                        || pool.token_file.is_some()
                        || pool.ca_certificate_file.is_some()
                    {
                        return Err(invalid("EC2 SSH discovery fields are invalid"));
                    }
                    let region = pool
                        .region
                        .ok_or_else(|| invalid("EC2 region is required"))?;
                    if region.len() > 64
                        || region.is_empty()
                        || !region.bytes().all(|byte| {
                            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-'
                        })
                    {
                        return Err(invalid("EC2 region is invalid"));
                    }
                    let tags = pool.tags.unwrap_or_default();
                    if tags.is_empty()
                        || tags.len() > 64
                        || tags.iter().any(|(key, value)| {
                            key.is_empty()
                                || key.len() > 128
                                || value.len() > 256
                                || key.chars().chain(value.chars()).any(char::is_control)
                                || key.contains(['*', '?'])
                                || value.contains(['*', '?'])
                        })
                    {
                        return Err(invalid("EC2 membership tags are invalid"));
                    }
                    let refresh = pool.refresh_interval_seconds.unwrap_or(15);
                    let timeout = pool.request_timeout_seconds.unwrap_or(5);
                    if refresh == 0
                        || refresh > 86400
                        || timeout == 0
                        || timeout > 300
                        || timeout > refresh
                    {
                        return Err(invalid("EC2 discovery timing is invalid"));
                    }
                    let ready = pool
                        .ready_check_interval_seconds
                        .or(group.ready_check_interval_seconds)
                        .unwrap_or(DEFAULT_STATIC_SSH_READY_CHECK_INTERVAL_SECONDS);
                    let unavailable = pool
                        .unavailable_check_interval_seconds
                        .or(group.unavailable_check_interval_seconds)
                        .unwrap_or(DEFAULT_STATIC_SSH_UNAVAILABLE_CHECK_INTERVAL_SECONDS);
                    let check = pool
                        .check_timeout_seconds
                        .or(group.check_timeout_seconds)
                        .unwrap_or(DEFAULT_STATIC_SSH_CHECK_TIMEOUT_SECONDS);
                    validate_ssh_leaf(
                        capacity,
                        ready,
                        unavailable,
                        check,
                        &identity_file,
                        &known_hosts_file,
                        &ssh_program,
                    )?;
                    if !valid_ssh_destination(&format!("{ssh_user}@127.0.0.1")) {
                        return Err(invalid("EC2 SSH user is invalid"));
                    }
                    if let Some(credentials) = &pool.credentials {
                        for path in [
                            &credentials.access_key_id_file,
                            &credentials.secret_access_key_file,
                        ]
                        .into_iter()
                        .chain(credentials.session_token_file.iter())
                        {
                            if !path.is_absolute() {
                                return Err(invalid("EC2 credential path must be absolute"));
                            }
                        }
                    }
                    ec2_sources.push(StaticSshEc2Config {
                        template: StaticSshBackendConfig {
                            input_source,
                            input_substitution_timeout,
                            target: BackendTarget::new(
                                &name,
                                BackendKind::StaticSsh,
                                &system,
                                &features,
                            )?
                            .with_selection_priority(selection_priority)?,
                            maximum_concurrent_builds: capacity,
                            maximum_connections,
                            ready_check_interval: Duration::from_secs(ready),
                            unavailable_check_interval: Duration::from_secs(unavailable),
                            check_timeout: Duration::from_secs(check),
                            destination: format!("{ssh_user}@127.0.0.1"),
                            port: 22,
                            identity_file,
                            known_hosts_file,
                            ssh_program,
                        },
                        ssh_user,
                        region,
                        tags,
                        credentials: pool.credentials,
                        address: pool.address.unwrap_or_default(),
                        refresh_interval: Duration::from_secs(refresh),
                        request_timeout: Duration::from_secs(timeout),
                    });
                }
                _ => return Err(invalid("SSH backend source is invalid")),
            }
        }
    }
    if static_backends.len() > MAXIMUM_STATIC_SSH_BACKENDS
        || consul_sources.len() + ec2_sources.len() > MAXIMUM_STATIC_SSH_CONSUL_SOURCES
    {
        return Err(invalid("SSH backend count exceeds limit"));
    }
    Ok((static_backends, consul_sources, ec2_sources))
}

fn validate_ssh_connections(maximum: usize) -> io::Result<()> {
    if maximum == 0 || maximum > MAXIMUM_BACKEND_CONCURRENT_BUILDS {
        return Err(invalid("static SSH connection limit is invalid"));
    }
    Ok(())
}

fn validate_ssh_leaf(
    capacity: usize,
    ready: u64,
    unavailable: u64,
    timeout: u64,
    identity_file: &Path,
    known_hosts_file: &Path,
    ssh_program: &Path,
) -> io::Result<()> {
    validate_backend_capacity(capacity)?;
    if ready == 0
        || ready > MAXIMUM_STATIC_SSH_CHECK_INTERVAL_SECONDS
        || unavailable == 0
        || unavailable > MAXIMUM_STATIC_SSH_CHECK_INTERVAL_SECONDS
        || timeout == 0
        || timeout > MAXIMUM_STATIC_SSH_CHECK_TIMEOUT_SECONDS
    {
        return Err(invalid("SSH health timing bounds are invalid"));
    }
    validate_identity_file(identity_file)?;
    validate_known_hosts_file(known_hosts_file)?;
    validate_executable_file(ssh_program, "SSH program is invalid")
}

pub(super) fn validate_nomad_backends(
    raw: Vec<RawNomadConfig>,
    default_transfer_endpoint: &str,
) -> io::Result<Vec<NomadBackendConfig>> {
    let mut backends = Vec::new();
    for group in raw {
        for (backend_name, backend) in group.backends {
            if backends.len() == MAXIMUM_NOMAD_BACKENDS {
                return Err(invalid("Nomad backend count exceeds limit"));
            }
            let name = validate_subject(backend_name, "Nomad backend name is invalid")?;
            if backends
                .iter()
                .any(|existing: &NomadBackendConfig| existing.target.name() == name)
            {
                return Err(invalid("Nomad backend name is ambiguous"));
            }
            let system = backend
                .system
                .or_else(|| group.system.clone())
                .ok_or_else(|| invalid("Nomad system is required"))?;
            let supported_features = backend
                .supported_features
                .or_else(|| group.supported_features.clone())
                .unwrap_or_default();
            let maximum_concurrent_builds = backend
                .maximum_concurrent_builds
                .or(group.maximum_concurrent_builds)
                .ok_or_else(|| invalid("Nomad concurrency is required"))?;
            let selection_priority = backend
                .selection_priority
                .or(group.selection_priority)
                .unwrap_or(1);
            let max_retries = backend.max_retries.or(group.max_retries).unwrap_or(0);
            let endpoint = backend
                .endpoint
                .or_else(|| group.endpoint.clone())
                .ok_or_else(|| invalid("Nomad endpoint is required"))?;
            let namespace = backend
                .namespace
                .or_else(|| group.namespace.clone())
                .ok_or_else(|| invalid("Nomad namespace is required"))?;
            let node_pool = backend
                .node_pool
                .or_else(|| group.node_pool.clone())
                .unwrap_or_else(|| "default".to_owned());
            let driver = backend
                .driver
                .or_else(|| group.driver.clone())
                .ok_or_else(|| invalid("Nomad task driver is required"))?;
            let job_name_scope = backend
                .job_name_scope
                .or_else(|| group.job_name_scope.clone())
                .ok_or_else(|| invalid("Nomad job-name scope is required"))?;
            let poll_interval_seconds = backend
                .poll_interval_seconds
                .or(group.poll_interval_seconds)
                .ok_or_else(|| invalid("Nomad poll interval is required"))?;
            let runtime_limit_seconds = backend
                .runtime_limit_seconds
                .or(group.runtime_limit_seconds)
                .ok_or_else(|| invalid("Nomad runtime limit is required"))?;

            let cleanup_timeout_seconds = backend
                .cleanup_timeout_seconds
                .or(group.cleanup_timeout_seconds)
                .unwrap_or(30);
            if !(1..=120).contains(&cleanup_timeout_seconds) {
                return Err(invalid(
                    "Nomad cleanup timeout must be between 1 and 120 seconds",
                ));
            }

            validate_backend_capacity(maximum_concurrent_builds)?;
            if max_retries > MAXIMUM_NOMAD_RETRIES {
                return Err(invalid("Nomad retry count exceeds limit"));
            }
            if !valid_nomad_endpoint(&endpoint) {
                return Err(invalid("Nomad endpoint is invalid"));
            }
            let namespace = validate_subject(namespace, "Nomad namespace is invalid")?;
            let node_pool = validate_subject(node_pool, "Nomad node pool is invalid")?;
            let driver = validate_subject(driver, "Nomad task driver is invalid")?;
            let job_name_scope =
                validate_subject(job_name_scope, "Nomad job-name scope is invalid")?;
            if poll_interval_seconds == 0
                || poll_interval_seconds > MAXIMUM_NOMAD_POLL_INTERVAL_SECONDS
                || runtime_limit_seconds == 0
                || runtime_limit_seconds > MAXIMUM_NOMAD_RUNTIME_LIMIT_SECONDS
                || poll_interval_seconds > runtime_limit_seconds
            {
                return Err(invalid("Nomad timing bounds are invalid"));
            }

            let resources = validate_nomad_resources(
                backend
                    .resources
                    .or_else(|| group.resources.clone())
                    .ok_or_else(|| invalid("Nomad resources are required"))?,
            )?;
            let priority =
                validate_nomad_priority(backend.priority.or_else(|| group.priority.clone()))?;
            let constraints = validate_nomad_constraints(
                backend
                    .constraints
                    .or_else(|| group.constraints.clone())
                    .unwrap_or_default(),
            )?;
            let resource_profiles = validate_nomad_resource_profiles(
                backend
                    .resource_profiles
                    .or_else(|| group.resource_profiles.clone())
                    .unwrap_or_default(),
                &supported_features,
                constraints.len(),
            )?;
            let token_file = backend
                .token_file
                .or_else(|| group.token_file.clone())
                .map(|path| validate_protected_file(path, "Nomad token file is invalid"))
                .transpose()?;
            let ca_certificate_file = backend
                .ca_certificate_file
                .or_else(|| group.ca_certificate_file.clone())
                .map(|path| validate_public_file(path, "Nomad CA certificate file is invalid"))
                .transpose()?;
            let client_certificate_file = backend
                .client_certificate_file
                .or_else(|| group.client_certificate_file.clone())
                .map(|path| validate_public_file(path, "Nomad client certificate file is invalid"))
                .transpose()?;
            let client_key_file = backend
                .client_key_file
                .or_else(|| group.client_key_file.clone())
                .map(|path| validate_protected_file(path, "Nomad client key file is invalid"))
                .transpose()?;
            if client_certificate_file.is_some() != client_key_file.is_some() {
                return Err(invalid(
                    "Nomad client certificate and key must be configured together",
                ));
            }
            let driver_config = validate_driver_config(
                backend
                    .driver_config
                    .or_else(|| group.driver_config.clone())
                    .unwrap_or_default(),
            )?;
            let transfer_endpoint = backend
                .transfer_endpoint
                .or_else(|| group.transfer_endpoint.clone())
                .unwrap_or_else(|| default_transfer_endpoint.to_owned());
            if !valid_nomad_transfer_endpoint(&transfer_endpoint) {
                return Err(invalid("Nomad transfer endpoint is invalid"));
            }
            let callback_connect = backend
                .callback_connect
                .or_else(|| group.callback_connect.clone())
                .map(|connect| -> io::Result<NomadCallbackConnect> {
                    if connect.local_bind_port == 0 {
                        return Err(invalid("Nomad callback Connect port is invalid"));
                    }
                    Ok(NomadCallbackConnect {
                        source_service: validate_subject(
                            connect.source_service,
                            "Nomad callback source service is invalid",
                        )?,
                        destination_service: validate_subject(
                            connect.destination_service,
                            "Nomad callback destination service is invalid",
                        )?,
                        local_bind_port: connect.local_bind_port,
                        sidecar_image: connect.sidecar_image,
                    })
                })
                .transpose()?;
            let transfer_authentication = validate_nomad_transfer_authentication(
                backend
                    .transfer_authentication
                    .or_else(|| group.transfer_authentication.clone())
                    .ok_or_else(|| invalid("Nomad transfer authentication is required"))?,
            )?;
            let store = validate_nomad_store(
                backend
                    .store
                    .or_else(|| group.store.clone())
                    .ok_or_else(|| invalid("Nomad store is required"))?,
            )?;
            let transfer_limits = validate_nomad_transfer_limits(
                backend.transfer_limits,
                group.transfer_limits.clone(),
            )?;
            let prestart = backend
                .prestart
                .or_else(|| group.prestart.clone())
                .map(validate_nomad_prestart)
                .transpose()?;
            let environment = validate_nomad_environment(
                backend
                    .environment
                    .or_else(|| group.environment.clone())
                    .unwrap_or_default(),
                true,
            )?;
            let sidecars = validate_nomad_sidecars(
                backend
                    .sidecars
                    .or_else(|| group.sidecars.clone())
                    .unwrap_or_default(),
            )?;
            let completion_hook = backend
                .completion_hook
                .or_else(|| group.completion_hook.clone());
            if let Some(hook) = &completion_hook {
                hook.validate(transfer_limits.transfer_idle_timeout())?;
            }
            let workload_identities = validate_nomad_workload_identities(
                backend
                    .workload_identities
                    .or_else(|| group.workload_identities.clone())
                    .unwrap_or_default(),
            )?;
            let speculative_placement_timeout =
                backend.speculative_placement_timeout_seconds.unwrap_or(5);
            if !(1..=120).contains(&speculative_placement_timeout) {
                return Err(invalid(
                    "Nomad speculative placement timeout must be between 1 and 120 seconds",
                ));
            }
            backends.push(NomadBackendConfig {
                producer_affinity_priority: true,
                input_source: backend
                    .input_source
                    .or(group.input_source)
                    .unwrap_or_default(),
                input_substitution_timeout: validate_input_substitution_timeout(
                    backend
                        .input_substitution_timeout_seconds
                        .or(group.input_substitution_timeout_seconds),
                )?,
                speculative_placement_timeout: Duration::from_secs(speculative_placement_timeout),
                shared_node_store: backend.shared_node_store.unwrap_or(false),
                target: BackendTarget::new(
                    &name,
                    BackendKind::Nomad,
                    &system,
                    &supported_features,
                )?
                .with_selection_priority(selection_priority)?,
                maximum_concurrent_builds,
                max_retries,
                endpoint,
                namespace,
                node_pool,
                token_file,
                ca_certificate_file,
                client_certificate_file,
                client_key_file,
                driver,
                driver_config,
                resources,
                priority,
                resource_profiles,
                job_name_scope,
                poll_interval: Duration::from_secs(poll_interval_seconds),
                runtime_limit: Duration::from_secs(runtime_limit_seconds),
                cleanup_timeout: Duration::from_secs(cleanup_timeout_seconds),
                constraints,
                transfer_endpoint,
                transfer_compression: backend
                    .transfer_compression
                    .or(group.transfer_compression)
                    .unwrap_or_default(),
                callback_connect,
                transfer_authentication,
                store,
                transfer_limits,
                prestart,
                environment,
                sidecars,
                completion_hook,
                workload_identities,
            });
        }
    }
    Ok(backends)
}

pub(super) fn validate_nomad_transfer_authentication(
    raw: RawNomadTransferAuthentication,
) -> io::Result<NomadTransferAuthentication> {
    match raw {
        RawNomadTransferAuthentication::WorkloadIdentity {
            issuer,
            verify_issuer,
            jwks_url,
            audience,
            ca_certificate_file,
        } => {
            if issuer
                .as_deref()
                .is_some_and(|value| !valid_nomad_endpoint(value))
                || !valid_nomad_endpoint(&jwks_url)
                || (verify_issuer && issuer.is_none())
            {
                return Err(invalid("Nomad workload identity endpoint is invalid"));
            }
            let audience =
                validate_subject(audience, "Nomad workload identity audience is invalid")?;
            let ca_certificate_file = ca_certificate_file
                .map(|path| {
                    validate_public_file(path, "Nomad workload identity CA file is invalid")
                })
                .transpose()?;
            Ok(NomadTransferAuthentication::WorkloadIdentity {
                issuer,
                verify_issuer,
                jwks_url,
                audience,
                ca_certificate_file,
            })
        }
        RawNomadTransferAuthentication::Hmac {
            key_id,
            secret_file,
        } => Ok(NomadTransferAuthentication::Hmac {
            key_id: validate_subject(key_id, "Nomad transfer HMAC key ID is invalid")?,
            secret_file: validate_protected_file(
                secret_file,
                "Nomad transfer HMAC secret file is invalid",
            )?,
        }),
    }
}

pub(super) fn validate_nomad_store(raw: RawNomadStoreConfig) -> io::Result<NomadStoreConfig> {
    match raw {
        RawNomadStoreConfig::Daemon { uri } => {
            if uri.is_empty()
                || uri.len() > MAXIMUM_NOMAD_STORE_URI_BYTES
                || uri
                    .bytes()
                    .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace())
            {
                return Err(invalid("Nomad store URI is invalid"));
            }
            crate::store::daemon::GatewayStoreEndpoint::parse(&uri).map_err(|_| {
                invalid("Nomad store URI must be unix:///absolute/socket without query or fragment")
            })?;
            Ok(NomadStoreConfig { uri })
        }
    }
}

pub(super) fn validate_nomad_transfer_limits(
    backend: Option<RawNomadTransferLimits>,
    group: Option<RawNomadTransferLimits>,
) -> io::Result<NomadTransferLimits> {
    let backend = backend.unwrap_or_default();
    let group = group.unwrap_or_default();
    let maximum_manifest_paths = backend
        .maximum_manifest_paths
        .or(group.maximum_manifest_paths)
        .unwrap_or(DEFAULT_NOMAD_MAXIMUM_MANIFEST_PATHS);
    let maximum_manifest_bytes = backend
        .maximum_manifest_bytes
        .or(group.maximum_manifest_bytes)
        .unwrap_or(DEFAULT_NOMAD_MAXIMUM_MANIFEST_BYTES);
    let maximum_input_nar_bytes = backend
        .maximum_input_nar_bytes
        .or(group.maximum_input_nar_bytes)
        .unwrap_or(DEFAULT_NOMAD_MAXIMUM_INPUT_NAR_BYTES);
    let maximum_total_input_bytes = backend
        .maximum_total_input_bytes
        .or(group.maximum_total_input_bytes)
        .unwrap_or(DEFAULT_NOMAD_MAXIMUM_TOTAL_INPUT_BYTES);
    let maximum_output_nar_bytes = backend
        .maximum_output_nar_bytes
        .or(group.maximum_output_nar_bytes)
        .unwrap_or(DEFAULT_NOMAD_MAXIMUM_OUTPUT_NAR_BYTES);
    let maximum_total_output_bytes = backend
        .maximum_total_output_bytes
        .or(group.maximum_total_output_bytes)
        .unwrap_or(DEFAULT_NOMAD_MAXIMUM_TOTAL_OUTPUT_BYTES);
    let maximum_frame_metadata_bytes = backend
        .maximum_frame_metadata_bytes
        .or(group.maximum_frame_metadata_bytes)
        .unwrap_or(DEFAULT_NOMAD_MAXIMUM_FRAME_METADATA_BYTES);
    let stream_buffer_bytes = backend
        .stream_buffer_bytes
        .or(group.stream_buffer_bytes)
        .unwrap_or(DEFAULT_NOMAD_STREAM_BUFFER_BYTES);
    let maximum_live_log_chunk_bytes = backend
        .maximum_live_log_chunk_bytes
        .or(group.maximum_live_log_chunk_bytes)
        .unwrap_or(DEFAULT_NOMAD_MAXIMUM_LIVE_LOG_CHUNK_BYTES);
    let live_log_queue_bytes = backend
        .live_log_queue_bytes
        .or(group.live_log_queue_bytes)
        .unwrap_or(DEFAULT_NOMAD_LIVE_LOG_QUEUE_BYTES);
    let transfer_idle_timeout_seconds = backend
        .transfer_idle_timeout_seconds
        .or(group.transfer_idle_timeout_seconds)
        .unwrap_or(DEFAULT_NOMAD_TRANSFER_IDLE_TIMEOUT_SECONDS);
    let setup_timeout_seconds = backend
        .setup_timeout_seconds
        .or(group.setup_timeout_seconds)
        .unwrap_or(DEFAULT_NOMAD_SETUP_TIMEOUT_SECONDS);
    let output_collection_timeout_seconds = backend
        .output_collection_timeout_seconds
        .or(group.output_collection_timeout_seconds)
        .unwrap_or(DEFAULT_NOMAD_OUTPUT_COLLECTION_TIMEOUT_SECONDS);
    let maximum_connection_lifetime_seconds = backend
        .maximum_connection_lifetime_seconds
        .or(group.maximum_connection_lifetime_seconds)
        .unwrap_or(DEFAULT_NOMAD_MAXIMUM_CONNECTION_LIFETIME_SECONDS);
    let authentication_lifetime_seconds = backend
        .authentication_lifetime_seconds
        .or(group.authentication_lifetime_seconds)
        .unwrap_or(DEFAULT_NOMAD_AUTHENTICATION_LIFETIME_SECONDS);
    let clock_skew_seconds = backend
        .clock_skew_seconds
        .or(group.clock_skew_seconds)
        .unwrap_or(DEFAULT_NOMAD_CLOCK_SKEW_SECONDS);
    let nonce_retention_seconds = backend
        .nonce_retention_seconds
        .or(group.nonce_retention_seconds)
        .unwrap_or(DEFAULT_NOMAD_NONCE_RETENTION_SECONDS);
    let reconnect_timeout_seconds = backend
        .reconnect_timeout_seconds
        .or(group.reconnect_timeout_seconds)
        .unwrap_or(DEFAULT_NOMAD_RECONNECT_TIMEOUT_SECONDS);
    let maximum_diagnostic_bytes = backend
        .maximum_diagnostic_bytes
        .or(group.maximum_diagnostic_bytes)
        .unwrap_or(DEFAULT_NOMAD_MAXIMUM_DIAGNOSTIC_BYTES);

    if maximum_manifest_paths == 0
        || maximum_manifest_paths > MAXIMUM_NOMAD_TRANSFER_PATHS
        || !valid_transfer_bytes(maximum_manifest_bytes)
        || !valid_transfer_bytes(maximum_input_nar_bytes)
        || !valid_transfer_bytes(maximum_total_input_bytes)
        || !valid_transfer_bytes(maximum_output_nar_bytes)
        || !valid_transfer_bytes(maximum_total_output_bytes)
        || maximum_input_nar_bytes > maximum_total_input_bytes
        || maximum_output_nar_bytes > maximum_total_output_bytes
        || !valid_transfer_memory(maximum_frame_metadata_bytes)
        || !valid_transfer_memory(stream_buffer_bytes)
        || !valid_transfer_memory(maximum_live_log_chunk_bytes)
        || !valid_transfer_memory(live_log_queue_bytes)
        || maximum_live_log_chunk_bytes > live_log_queue_bytes
        || !valid_transfer_timeout(transfer_idle_timeout_seconds)
        || !valid_transfer_timeout(setup_timeout_seconds)
        || !valid_transfer_timeout(output_collection_timeout_seconds)
        || !valid_transfer_timeout(maximum_connection_lifetime_seconds)
        || authentication_lifetime_seconds == 0
        || authentication_lifetime_seconds > MAXIMUM_NOMAD_AUTHENTICATION_SECONDS
        || clock_skew_seconds > MAXIMUM_NOMAD_AUTHENTICATION_SECONDS
        || nonce_retention_seconds == 0
        || nonce_retention_seconds > MAXIMUM_NOMAD_NONCE_RETENTION_SECONDS
        || nonce_retention_seconds < authentication_lifetime_seconds + clock_skew_seconds
        || !valid_transfer_timeout(reconnect_timeout_seconds)
        || !valid_transfer_memory(maximum_diagnostic_bytes)
    {
        return Err(invalid("Nomad transfer limits are invalid"));
    }
    Ok(NomadTransferLimits {
        maximum_manifest_paths,
        maximum_manifest_bytes,
        maximum_input_nar_bytes,
        maximum_total_input_bytes,
        maximum_output_nar_bytes,
        maximum_total_output_bytes,
        maximum_frame_metadata_bytes,
        stream_buffer_bytes,
        maximum_live_log_chunk_bytes,
        live_log_queue_bytes,
        transfer_idle_timeout: Duration::from_secs(transfer_idle_timeout_seconds),
        setup_timeout: Duration::from_secs(setup_timeout_seconds),
        output_collection_timeout: Duration::from_secs(output_collection_timeout_seconds),
        maximum_connection_lifetime: Duration::from_secs(maximum_connection_lifetime_seconds),
        authentication_lifetime: Duration::from_secs(authentication_lifetime_seconds),
        clock_skew: Duration::from_secs(clock_skew_seconds),
        nonce_retention: Duration::from_secs(nonce_retention_seconds),
        reconnect_timeout: Duration::from_secs(reconnect_timeout_seconds),
        maximum_diagnostic_bytes,
    })
}

pub(super) fn validate_nomad_prestart(
    raw: RawNomadPrestartConfig,
) -> io::Result<NomadPrestartConfig> {
    if !valid_transfer_timeout(raw.timeout_seconds) {
        return Err(invalid("Nomad prestart timeout is invalid"));
    }
    Ok(NomadPrestartConfig {
        driver: validate_subject(raw.driver, "Nomad prestart task driver is invalid")?,
        driver_config: validate_driver_config(raw.driver_config)?,
        resources: validate_nomad_resources(raw.resources)?,
        timeout: Duration::from_secs(raw.timeout_seconds),
    })
}

pub(super) fn validate_nomad_environment(
    environment: BTreeMap<String, String>,
    worker: bool,
) -> io::Result<BTreeMap<String, String>> {
    if environment.len() > 64
        || environment.iter().any(|(name, value)| {
            name.is_empty()
                || name.len() > 128
                || !name.bytes().enumerate().all(|(index, byte)| {
                    byte == b'_'
                        || byte.is_ascii_alphabetic()
                        || (index > 0 && byte.is_ascii_digit())
                })
                || value.len() > 4096
                || value.contains('\0')
                || (worker
                    && (name.starts_with("TELCHAR_")
                        || name.starts_with("NOMAD_")
                        || matches!(name.as_str(), "TRACEPARENT" | "TRACESTATE")))
        })
        || environment
            .iter()
            .map(|(name, value)| name.len() + value.len())
            .sum::<usize>()
            > 16 * 1024
    {
        return Err(invalid("Nomad task environment is invalid"));
    }
    Ok(environment)
}

fn validate_nomad_workload_identities(
    identities: Vec<NomadWorkloadIdentity>,
) -> io::Result<Vec<NomadWorkloadIdentity>> {
    let mut names = std::collections::BTreeSet::new();
    if identities.len() > 8
        || identities.iter().any(|identity| {
            identity.name.is_empty()
                || identity.name.len() > 128
                || !identity
                    .name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                || identity.name == "telchar_transfer"
                || !names.insert(&identity.name)
                || !(1..=86400).contains(&identity.ttl_seconds)
                || (!identity.env && !identity.file)
                || identity.audiences.is_empty()
                || identity.audiences.len() > 8
                || identity.audiences.iter().any(|audience| {
                    audience.is_empty()
                        || audience.len() > 256
                        || audience.chars().any(char::is_control)
                })
        })
    {
        return Err(invalid("Nomad workload identities are invalid"));
    }
    Ok(identities)
}

fn validate_nomad_sidecars(raw: Vec<RawNomadSidecar>) -> io::Result<Vec<NomadSidecar>> {
    if raw.len() > 8 {
        return Err(invalid("Nomad sidecar count exceeds limit"));
    }
    let mut sidecars: Vec<NomadSidecar> = Vec::new();
    for task in raw {
        let name = validate_subject(task.name, "Nomad sidecar name is invalid")?;
        if matches!(name.as_str(), "build" | "prestart")
            || name.starts_with("connect-proxy-")
            || sidecars.iter().any(|existing| existing.name == name)
        {
            return Err(invalid("Nomad sidecar name is reserved or duplicated"));
        }
        if !valid_transfer_timeout(task.kill_timeout_seconds) || task.templates.len() > 16 {
            return Err(invalid("Nomad sidecar bounds are invalid"));
        }
        let mut templates: Vec<NomadTaskTemplate> = Vec::new();
        for template in task.templates {
            let path = Path::new(&template.destination);
            if template.destination.len() > 1024
                || !template.destination.starts_with("local/")
                || path
                    .components()
                    .any(|part| !matches!(part, std::path::Component::Normal(_)))
                || template.destination.contains('\0')
                || template.data.len() > 64 * 1024
                || templates
                    .iter()
                    .any(|existing| existing.destination == template.destination)
            {
                return Err(invalid("Nomad sidecar template is invalid"));
            }
            templates.push(NomadTaskTemplate {
                destination: template.destination,
                data: template.data,
            });
        }
        if templates
            .iter()
            .map(|template| template.data.len())
            .sum::<usize>()
            > 64 * 1024
        {
            return Err(invalid("Nomad sidecar templates exceed limit"));
        }
        sidecars.push(NomadSidecar {
            name,
            driver: validate_subject(task.driver, "Nomad sidecar driver is invalid")?,
            driver_config: validate_driver_config(task.driver_config)?,
            resources: validate_nomad_resources(task.resources)?,
            kill_timeout: Duration::from_secs(task.kill_timeout_seconds),
            environment: validate_nomad_environment(task.environment, false)?,
            templates,
        });
    }
    Ok(sidecars)
}

fn valid_transfer_bytes(value: u64) -> bool {
    value > 0 && value <= MAXIMUM_NOMAD_TRANSFER_BYTES
}

pub(super) fn valid_transfer_memory(value: usize) -> bool {
    value > 0 && value <= MAXIMUM_NOMAD_TRANSFER_MEMORY_BYTES
}

pub(super) fn valid_transfer_timeout(value: u64) -> bool {
    value > 0 && value <= MAXIMUM_NOMAD_TRANSFER_TIMEOUT_SECONDS
}

pub(super) fn validate_unique_backend_names(
    local: Option<&LocalBackendConfig>,
    static_ssh: &[StaticSshBackendConfig],
    nomad: &[NomadBackendConfig],
) -> io::Result<()> {
    let mut names = std::collections::HashSet::new();
    for name in local
        .map(|backend| backend.target().name())
        .into_iter()
        .chain(static_ssh.iter().map(|backend| backend.target().name()))
        .chain(nomad.iter().map(|backend| backend.target().name()))
    {
        if !names.insert(name) {
            return Err(invalid("backend name is ambiguous"));
        }
    }
    Ok(())
}

pub(super) fn validate_nomad_constraints(
    raw: Vec<RawNomadConstraint>,
) -> io::Result<Vec<NomadConstraint>> {
    if raw.len() > MAXIMUM_NOMAD_CONSTRAINTS {
        return Err(invalid("Nomad constraint count exceeds limit"));
    }
    raw.into_iter()
        .map(|constraint| {
            if constraint.attribute.is_empty()
                || constraint.attribute.len() > MAXIMUM_NOMAD_CONSTRAINT_FIELD_BYTES
                || constraint.operator.is_empty()
                || constraint.operator.len() > MAXIMUM_NOMAD_CONSTRAINT_FIELD_BYTES
                || constraint.value.is_empty()
                || constraint.value.len() > MAXIMUM_NOMAD_CONSTRAINT_FIELD_BYTES
            {
                return Err(invalid("Nomad constraint is invalid"));
            }
            let attribute = &constraint.attribute;
            if attribute.starts_with('$')
                && !(attribute.starts_with("${")
                    && attribute.ends_with('}')
                    && ([
                        "${node.unique.id}",
                        "${node.datacenter}",
                        "${node.unique.name}",
                        "${node.class}",
                        "${node.pool}",
                    ]
                    .contains(&attribute.as_str())
                        || ["${attr.", "${device.", "${meta."].iter().any(|prefix| {
                            attribute
                                .strip_prefix(prefix)
                                .and_then(|key| key.strip_suffix('}'))
                                .is_some_and(|key| {
                                    !key.is_empty() && !key.contains(['$', '{', '}'])
                                })
                        })))
            {
                return Err(invalid(
                    "Nomad constraint attribute must be a literal or a supported ${...} reference",
                ));
            }
            Ok(NomadConstraint {
                attribute: constraint.attribute,
                operator: constraint.operator,
                value: constraint.value,
            })
        })
        .collect()
}

pub(super) fn validate_nomad_priority(raw: Option<RawNomadPriority>) -> io::Result<NomadPriority> {
    let raw = raw.unwrap_or(RawNomadPriority {
        minimum: DEFAULT_NOMAD_PRIORITY,
        default: DEFAULT_NOMAD_PRIORITY,
        maximum: DEFAULT_NOMAD_PRIORITY + 5,
    });
    validate_nomad_priority_values(raw.minimum, raw.default, raw.maximum)
}

fn validate_nomad_priority_values(
    minimum: u8,
    default: u8,
    maximum: u8,
) -> io::Result<NomadPriority> {
    if minimum < MINIMUM_NOMAD_PRIORITY
        || maximum > MAXIMUM_NOMAD_PRIORITY
        || minimum > default
        || default > maximum
    {
        return Err(invalid("Nomad priority is invalid"));
    }
    Ok(NomadPriority {
        minimum,
        default,
        maximum,
    })
}

pub(super) fn validate_nomad_resource_profiles(
    raw: Vec<RawNomadResourceProfile>,
    supported_features: &[String],
    base_constraint_count: usize,
) -> io::Result<Vec<NomadResourceProfile>> {
    if raw.len() > MAXIMUM_NOMAD_RESOURCE_PROFILES {
        return Err(invalid("Nomad resource profile count exceeds limit"));
    }
    let mut profiles = Vec::with_capacity(raw.len());
    for profile in raw {
        if profile.name == "default"
            || profiles.iter().any(|existing: &NomadResourceProfile| {
                existing.name() == profile.name
                    || existing.required_feature() == profile.required_feature
            })
            || !supported_features
                .iter()
                .any(|feature| feature == &profile.required_feature)
        {
            return Err(invalid("Nomad resource profile is invalid"));
        }
        let name = validate_profile_component(profile.name)?;
        let required_feature = validate_profile_component(profile.required_feature)?;
        let resources = validate_nomad_resources(RawNomadResources {
            cpu_mhz: profile.cpu_mhz,
            memory_mb: profile.memory_mb,
            memory_max_mb: profile.memory_max_mb,
            disk_mb: profile.disk_mb,
        })?;
        let priority = validate_nomad_priority_values(
            profile.priority_minimum,
            profile.priority_default,
            profile.priority_maximum,
        )?;
        if base_constraint_count.saturating_add(profile.constraints.len())
            > MAXIMUM_NOMAD_CONSTRAINTS
        {
            return Err(invalid("Nomad constraint count exceeds limit"));
        }
        let constraints = validate_nomad_constraints(profile.constraints)?;
        profiles.push(NomadResourceProfile {
            name,
            required_feature,
            resources,
            priority,
            constraints,
        });
    }
    Ok(profiles)
}

fn validate_profile_component(value: String) -> io::Result<String> {
    if value.is_empty()
        || value.len() > MAXIMUM_SUBJECT_BYTES
        || value
            .bytes()
            .any(|byte| !byte.is_ascii_alphanumeric() && !matches!(byte, b'-' | b'_' | b'.' | b'+'))
    {
        return Err(invalid("Nomad resource profile is invalid"));
    }
    Ok(value)
}

pub(super) fn validate_nomad_resources(raw: RawNomadResources) -> io::Result<NomadResources> {
    if raw.cpu_mhz == 0
        || raw.cpu_mhz > MAXIMUM_NOMAD_RESOURCE
        || raw.memory_mb == 0
        || raw.memory_mb > MAXIMUM_NOMAD_RESOURCE
        || raw.memory_max_mb.is_some_and(|memory_max_mb| {
            memory_max_mb < raw.memory_mb || memory_max_mb > MAXIMUM_NOMAD_RESOURCE
        })
        || raw.disk_mb == 0
        || raw.disk_mb > MAXIMUM_NOMAD_RESOURCE
    {
        return Err(invalid("Nomad resources are invalid"));
    }
    Ok(NomadResources {
        cpu_mhz: raw.cpu_mhz,
        memory_mb: raw.memory_mb,
        memory_max_mb: raw.memory_max_mb,
        disk_mb: raw.disk_mb,
    })
}

pub(super) fn validate_driver_config(
    raw: toml::Table,
) -> io::Result<serde_json::Map<String, serde_json::Value>> {
    if raw.is_empty() || raw.len() > MAXIMUM_NOMAD_DRIVER_CONFIG_ENTRIES {
        return Err(invalid("Nomad driver configuration is invalid"));
    }
    let value = toml_to_json(toml::Value::Table(raw), 0)?;
    if serde_json::to_vec(&value)
        .map_err(|_| invalid("Nomad driver configuration is invalid"))?
        .len()
        > MAXIMUM_NOMAD_DRIVER_CONFIG_BYTES
    {
        return Err(invalid("Nomad driver configuration exceeds limit"));
    }
    value
        .as_object()
        .cloned()
        .ok_or_else(|| invalid("Nomad driver configuration is invalid"))
}

pub(super) fn toml_to_json(value: toml::Value, depth: usize) -> io::Result<serde_json::Value> {
    if depth > MAXIMUM_NOMAD_DRIVER_CONFIG_DEPTH {
        return Err(invalid("Nomad driver configuration is invalid"));
    }
    match value {
        toml::Value::String(value) => Ok(value.into()),
        toml::Value::Integer(value) => Ok(value.into()),
        toml::Value::Float(value) if value.is_finite() => serde_json::Number::from_f64(value)
            .map(serde_json::Value::Number)
            .ok_or_else(|| invalid("Nomad driver configuration is invalid")),
        toml::Value::Boolean(value) => Ok(value.into()),
        toml::Value::Array(values) => values
            .into_iter()
            .map(|value| toml_to_json(value, depth + 1))
            .collect::<io::Result<Vec<_>>>()
            .map(serde_json::Value::Array),
        toml::Value::Table(values) => values
            .into_iter()
            .map(|(key, value)| Ok((key, toml_to_json(value, depth + 1)?)))
            .collect::<io::Result<serde_json::Map<_, _>>>()
            .map(serde_json::Value::Object),
        toml::Value::Datetime(_) | toml::Value::Float(_) => {
            Err(invalid("Nomad driver configuration is invalid"))
        }
    }
}

pub(super) fn valid_nomad_endpoint(value: &str) -> bool {
    valid_endpoint(value, &["http://", "https://"])
}

pub(super) fn valid_nomad_transfer_endpoint(value: &str) -> bool {
    valid_endpoint(value, &["ws://", "wss://"])
}

fn validate_input_substitution_timeout(seconds: Option<u64>) -> io::Result<Duration> {
    let seconds = seconds.unwrap_or(60);
    if seconds == 0 || seconds > MAXIMUM_NOMAD_RUNTIME_LIMIT_SECONDS {
        return Err(invalid("input substitution timeout is invalid"));
    }
    Ok(Duration::from_secs(seconds))
}
