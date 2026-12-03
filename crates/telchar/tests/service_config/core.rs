//! Tests core configuration.

use std::time::Duration;

use super::*;

#[test]
fn rejects_unsupported_execution_backends() {
    let mut environment = Environment::default();
    let root = fixture_root("unsupported-backend");
    let config = root.join("telchar.toml");
    environment.set("TELCHAR_CONFIG", &config);
    for contents in [
        "[[backends.microvm]]\nname = \"arm\"\n",
        "[backends]\nmicrovm_bind = \"127.0.0.1:8443\"\n",
    ] {
        fs::write(&config, contents).unwrap();
        assert!(load(&environment).is_err(), "unsupported backend accepted");
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn stored_build_limits_are_validated_and_require_restart() {
    let mut environment = Environment::default();
    let root = fixture_root("stored-build-nodes");
    let path = root.join("telchar.toml");
    environment.set("TELCHAR_CONFIG", &path);
    fs::write(&path, "route_trivial_local = false\n").unwrap();
    let default = load(&environment).unwrap();
    assert_eq!(
        default.stored_build_limits(),
        telchar::build::StoredBuildLimits::default()
    );
    for (field, value) in [
        ("maximum_stored_build_nodes", 8192),
        ("maximum_stored_build_depth", 64),
        ("maximum_stored_build_bytes", 134217728),
    ] {
        fs::write(
            &path,
            format!("route_trivial_local = false\n{field} = {value}\n"),
        )
        .unwrap();
        let configured = load(&environment).unwrap();
        assert!(default.validate_static_ssh_reload(&configured).is_err());
        let actual = match field {
            "maximum_stored_build_nodes" => configured.stored_build_limits().maximum_nodes() as u64,
            "maximum_stored_build_depth" => configured.stored_build_limits().maximum_depth() as u64,
            _ => configured.stored_build_limits().maximum_bytes(),
        };
        assert_eq!(actual, value);
        fs::write(&path, format!("route_trivial_local = false\n{field} = 0\n")).unwrap();
        assert!(load(&environment).is_err());
    }
    assert_eq!(default.stored_build_limits().read_workers(), 8);
    for workers in [1, 16, 64] {
        fs::write(
            &path,
            format!("route_trivial_local = false\nstored_build_read_workers = {workers}\n"),
        )
        .unwrap();
        let configured = load(&environment).unwrap();
        assert_eq!(configured.stored_build_limits().read_workers(), workers);
        assert!(default.validate_static_ssh_reload(&configured).is_err());
    }
    for workers in [0, 65] {
        fs::write(
            &path,
            format!("route_trivial_local = false\nstored_build_read_workers = {workers}\n"),
        )
        .unwrap();
        assert!(load(&environment).is_err());
    }
    assert_eq!(default.stored_build_limits().maximum_depth(), 256);
    for depth in [129, 4096, 1_000_000] {
        fs::write(
            &path,
            format!("route_trivial_local = false\nmaximum_stored_build_depth = {depth}\n"),
        )
        .unwrap();
        assert_eq!(
            load(&environment)
                .unwrap()
                .stored_build_limits()
                .maximum_depth(),
            depth
        );
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn direct_store_node_limit_is_positive_and_requires_restart() {
    let mut environment = Environment::default();
    let root = fixture_root("direct-store-node-limit");
    let path = root.join("telchar.toml");
    environment.set("TELCHAR_CONFIG", &path);
    fs::write(&path, "route_trivial_local = false\n").unwrap();
    let defaults = load(&environment).unwrap();
    assert_eq!(defaults.direct_store_max_concurrent_nodes(), 8);
    fs::write(
        &path,
        "route_trivial_local = false\ndirect_store_max_concurrent_nodes = 3\n",
    )
    .unwrap();
    let configured = load(&environment).unwrap();
    assert_eq!(configured.direct_store_max_concurrent_nodes(), 3);
    assert!(defaults.validate_static_ssh_reload(&configured).is_err());
    for value in ["0", "-1", "true"] {
        fs::write(
            &path,
            format!("route_trivial_local = false\ndirect_store_max_concurrent_nodes = {value}\n"),
        )
        .unwrap();
        assert!(load(&environment).is_err());
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn speculative_dependents_default_enabled_and_require_restart() {
    let mut environment = Environment::default();
    let root = fixture_root("speculative-dependents");
    let path = root.join("telchar.toml");
    environment.set("TELCHAR_CONFIG", &path);
    fs::write(&path, "route_trivial_local = false\n").unwrap();
    let defaults = load(&environment).unwrap();
    assert!(defaults.direct_store_speculative_dependents());
    fs::write(
        &path,
        "route_trivial_local = false\ndirect_store_speculative_dependents = false\n",
    )
    .unwrap();
    let disabled = load(&environment).unwrap();
    assert!(!disabled.direct_store_speculative_dependents());
    assert!(defaults.validate_static_ssh_reload(&disabled).is_err());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn direct_store_failure_policy_defaults_and_requires_restart() {
    let mut environment = Environment::default();
    let root = fixture_root("direct-store-policy");
    let path = root.join("telchar.toml");
    environment.set("TELCHAR_CONFIG", &path);
    fs::write(&path, "route_trivial_local = false\n").unwrap();
    let defaults = load(&environment).unwrap();
    assert!(!defaults.direct_store_keep_going());
    assert!(defaults.direct_store_continue_after_failure());
    for contents in [
        "route_trivial_local = false\ndirect_store_keep_going = true\n",
        "route_trivial_local = false\ndirect_store_continue_after_failure = false\n",
    ] {
        fs::write(&path, contents).unwrap();
        let configured = load(&environment).unwrap();
        assert!(defaults.validate_static_ssh_reload(&configured).is_err());
        assert_ne!(
            (
                configured.direct_store_keep_going(),
                configured.direct_store_continue_after_failure()
            ),
            (false, true)
        );
    }
    fs::write(
        &path,
        "route_trivial_local = false\ndirect_store_keep_going = 1\n",
    )
    .unwrap();
    assert!(load(&environment).is_err());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn upload_audit_is_optional_and_strict() {
    let mut environment = Environment::default();
    let root = fixture_root("upload-audit");
    let config = root.join("telchar.toml");
    environment.set("TELCHAR_CONFIG", &config);
    fs::write(&config, "route_trivial_local = false\n").unwrap();
    let default = load(&environment);
    fs::write(
        &config,
        "route_trivial_local = false\n[audit]\nenabled = true\n",
    )
    .unwrap();
    let enabled = load(&environment);
    fs::write(
        &config,
        "route_trivial_local = false\n[audit]\nenabled = false\n",
    )
    .unwrap();
    let disabled = load(&environment);
    fs::write(
        &config,
        "route_trivial_local = false\n[audit]\nenabled = true\nunknown = true\n",
    )
    .unwrap();
    let invalid = load(&environment);
    fs::remove_dir_all(root).unwrap();
    assert!(default.is_ok(), "default config: {default:?}");
    assert!(enabled.is_ok(), "audit config: {enabled:?}");
    assert!(disabled.is_ok(), "disabled audit config: {disabled:?}");
    let default = default.unwrap();
    assert_eq!(default, disabled.unwrap());
    assert_ne!(default, enabled.unwrap());
    assert!(invalid.is_err(), "unknown audit option accepted");
}

#[test]
fn rejects_database_url_file_with_unsafe_permissions() {
    let mut environment = Environment::default();
    let root = fixture_root("unsafe-database-url");
    let database_url_file = root.join("database-url");
    fs::write(&database_url_file, "postgresql://telchar@localhost/telchar")
        .expect("database URL writes");
    fs::set_permissions(&database_url_file, fs::Permissions::from_mode(0o644))
        .expect("database URL permissions set");
    let config_path = root.join("telchar.toml");
    fs::write(
        &config_path,
        format!(
            "route_trivial_local = false\n[database]\nurl_file = \"{}\"\n",
            database_url_file.display()
        ),
    )
    .expect("configuration writes");
    environment.set("TELCHAR_CONFIG", &config_path);

    let error = load(&environment).expect_err("unsafe database URL file rejects");

    assert_eq!(error.to_string(), "database URL file is invalid");
    fs::remove_dir_all(root).expect("fixture removes");
}

#[test]
fn database_credentials_follow_symlinks_and_validate_rotated_targets() {
    let mut environment = Environment::default();
    let root = fixture_root("linked-database-url");
    let target = root.join("credential");
    let link = root.join("database-url");
    fs::write(&target, "host=/run/postgresql user=telchar dbname=telchar").unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let config = root.join("telchar.toml");
    fs::write(
        &config,
        format!(
            "route_trivial_local = false\n[database]\nurl_file = {:?}\n",
            link
        ),
    )
    .unwrap();
    environment.set("TELCHAR_CONFIG", &config);
    let result = load(&environment);
    fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
    let unsafe_target = load(&environment);
    fs::remove_file(&target).unwrap();
    let dangling = load(&environment);
    fs::create_dir(&target).unwrap();
    let directory = load(&environment);
    assert!(result.is_ok(), "protected symlink credential: {result:?}");
    assert!(unsafe_target.is_err(), "unsafe target permissions accepted");
    assert!(dangling.is_err(), "dangling credential accepted");
    assert!(directory.is_err(), "directory credential accepted");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn loads_strict_toml_and_identity_mappings() {
    let mut environment = Environment::default();
    let root = fixture_root("toml");
    let database_url_file = root.join("database-url");
    fs::write(
        &database_url_file,
        "postgresql://telchar@localhost/telchar\n",
    )
    .expect("database URL writes");
    fs::set_permissions(&database_url_file, fs::Permissions::from_mode(0o600))
        .expect("database URL permissions set");
    let config_path = root.join("telchar.toml");
    fs::write(
        &config_path,
        format!(
            r#"route_trivial_local = false

running_disconnect_policy = "cancel-running"
output_retention_seconds = 7200
maximum_retained_input_bytes = 1048576

[database]
url_file = "{}"
ownership_renewal_seconds = 7
ownership_lease_seconds = 28

[ipc]
socket = "/run/telchar/daemon.sock"
maximum_sessions = 32

[identity.credentials."ssh-pubkey:SHA256:abc"]
audit_subject = "developer"
quota_subject = "engineering"

[identity.credentials."ssh-pubkey:SHA256:def"]
audit_subject = "automation"
quota_subject = "engineering"

[scheduling.default]
maximum_queued_builds = 20
maximum_active_builds = 4

[scheduling.subjects.release-engineering]
maximum_queued_builds = 100
maximum_active_builds = 16

[backends]
permit_wait_seconds = 30

[backends.local]
name = "local"
system = "x86_64-linux"
supported_features = ["kvm"]
maximum_concurrent_builds = 2
selection_priority = 7
"#,
            database_url_file.display()
        ),
    )
    .expect("configuration writes");
    environment.set("TELCHAR_CONFIG", &config_path);

    let config = load(&environment).expect("configuration loads");

    assert_eq!(config.backend_targets().count(), 1);
    assert_eq!(
        config.running_disconnect_policy(),
        telchar::service::deployment::RunningDisconnectPolicy::CancelRunning
    );
    assert_eq!(config.output_retention().seconds(), 7200);
    assert_eq!(config.maximum_retained_input_bytes(), 1_048_576);
    assert_eq!(
        config.database_url().expect("database configured"),
        "postgresql://telchar@localhost/telchar"
    );
    assert_eq!(config.ownership_renewal_interval(), Duration::from_secs(7));
    assert_eq!(config.ownership_lease_duration(), Duration::from_secs(28));
    assert_eq!(
        config.ipc_socket().expect("IPC socket configured"),
        Path::new("/run/telchar/daemon.sock")
    );
    assert_eq!(config.maximum_ipc_sessions(), 32);
    assert!(config.nomad_callback().is_none());
    assert_eq!(config.backend_permit_wait().as_secs(), 30);
    assert_eq!(
        config.scheduling_limits("unknown-subject"),
        telchar::service::config::SchedulingLimits::new(20, 4).expect("limits are valid")
    );
    assert_eq!(
        config.scheduling_limits("release-engineering"),
        telchar::service::config::SchedulingLimits::new(100, 16).expect("limits are valid")
    );
    let local = config.local_backend().expect("local backend exists");
    assert_eq!(local.target().name(), "local");
    assert_eq!(local.maximum_concurrent_builds(), 2);
    assert_eq!(local.target().selection_priority(), 7);
    let mapping = config
        .credential_mapping("ssh-pubkey:SHA256:abc")
        .expect("credential mapping exists");
    assert_eq!(mapping.audit_subject.as_deref(), Some("developer"));
    assert_eq!(mapping.quota_subject.as_deref(), Some("engineering"));
    let second_mapping = config
        .credential_mapping("ssh-pubkey:SHA256:def")
        .expect("second credential mapping exists");
    assert_eq!(second_mapping.audit_subject.as_deref(), Some("automation"));
    assert_eq!(second_mapping.quota_subject.as_deref(), Some("engineering"));

    fs::remove_dir_all(root).expect("fixture removes");
}

#[test]
fn backend_names_are_unique_across_backend_kinds() {
    let mut environment = Environment::default();
    let root = fixture_root("duplicate-backend-name");
    let config_path = root.join("telchar.toml");
    fs::write(
        &config_path,
        r#"route_trivial_local = false

[backends.local]
name = "builder"
system = "x86_64-linux"
maximum_concurrent_builds = 1

[[backends.nomad]]
[backends.nomad.builder]
system = "aarch64-linux"
maximum_concurrent_builds = 1
endpoint = "http://nomad.example:4646"
namespace = "telchar"
driver = "raw_exec"
job_name_scope = "prod"
poll_interval_seconds = 2
runtime_limit_seconds = 60

transfer_endpoint = "ws://telchar.example:7443"

[backends.nomad.builder.transfer_authentication]
mode = "workload-identity"
issuer = "http://nomad.example:4646"
jwks_url = "http://nomad.example:4646/.well-known/jwks.json"
audience = "telchar-transfer"

[backends.nomad.builder.store]
mode = "daemon"
uri = "unix:///nix/var/nix/daemon-socket/socket"

[backends.nomad.builder.transfer_limits]
maximum_manifest_paths = 1024
maximum_manifest_bytes = 1048576
maximum_input_nar_bytes = 1073741824
maximum_total_input_bytes = 8589934592
maximum_output_nar_bytes = 1073741824
maximum_total_output_bytes = 8589934592
maximum_frame_metadata_bytes = 65536
stream_buffer_bytes = 262144
maximum_live_log_chunk_bytes = 65536
live_log_queue_bytes = 1048576
transfer_idle_timeout_seconds = 30
setup_timeout_seconds = 300
output_collection_timeout_seconds = 300
maximum_connection_lifetime_seconds = 3600
authentication_lifetime_seconds = 300
clock_skew_seconds = 30
nonce_retention_seconds = 600
reconnect_timeout_seconds = 30
maximum_diagnostic_bytes = 65536

[backends.nomad.builder.resources]
cpu_mhz = 1000
memory_mb = 1024
disk_mb = 4096

[backends.nomad.builder.driver_config]
command = "/opt/telchar/bin/nomad-worker"
"#,
    )
    .expect("configuration writes");
    environment.set("TELCHAR_CONFIG", &config_path);

    assert_eq!(
        load(&environment)
            .expect_err("duplicate backend name rejects")
            .kind(),
        std::io::ErrorKind::InvalidInput
    );

    fs::remove_dir_all(root).expect("fixture removes");
}

#[test]
fn explicit_config_is_required_and_unknown_fields_fail_closed() {
    let mut environment = Environment::default();
    let root = fixture_root("invalid");
    environment.set("TELCHAR_CONFIG", root.join("missing.toml"));
    assert_eq!(
        load(&environment)
            .expect_err("explicit missing configuration rejects")
            .kind(),
        std::io::ErrorKind::InvalidInput
    );

    let config_path = root.join("unknown.toml");
    fs::write(&config_path, "unknown = true\n").expect("configuration writes");
    environment.set("TELCHAR_CONFIG", &config_path);
    assert_eq!(
        load(&environment)
            .expect_err("unknown field rejects")
            .kind(),
        std::io::ErrorKind::InvalidInput
    );

    fs::remove_dir_all(root).expect("fixture removes");
}

#[test]
fn absent_default_file_requires_explicit_trivial_local_policy() {
    let environment = Environment::default();
    let error =
        load(&environment).expect_err("default-on routing requires a configured local identity");
    assert_eq!(
        error.to_string(),
        "local_trivial_backend must name the configured local backend when route_trivial_local is enabled"
    );
}

#[test]
fn invalid_scheduling_limits_fail_closed() {
    let mut environment = Environment::default();
    let root = fixture_root("invalid-scheduling");
    let config_path = root.join("telchar.toml");

    for scheduling in [
        "route_trivial_local = false\n[scheduling.default]\nmaximum_queued_builds = 0\nmaximum_active_builds = 1\n",
        "route_trivial_local = false\n[scheduling.default]\nmaximum_queued_builds = 1\nmaximum_active_builds = 0\n",
        "route_trivial_local = false\n[scheduling.subjects.alice]\nmaximum_queued_builds = 65537\nmaximum_active_builds = 1\n",
        "route_trivial_local = false\n[scheduling.subjects.alice]\nmaximum_queued_builds = 1\nmaximum_active_builds = 65537\n",
    ] {
        fs::write(&config_path, scheduling).expect("configuration writes");
        environment.set("TELCHAR_CONFIG", &config_path);
        assert_eq!(
            load(&environment)
                .expect_err("invalid scheduling limit rejects")
                .kind(),
            std::io::ErrorKind::InvalidInput
        );
    }

    fs::remove_dir_all(root).expect("fixture removes");
}

#[test]
fn invalid_database_ownership_durations_fail_closed() {
    let mut environment = Environment::default();
    let root = fixture_root("invalid-ownership-duration");
    let config_path = root.join("telchar.toml");

    for database in [
        "ownership_renewal_seconds = 0\nownership_lease_seconds = 20",
        "ownership_renewal_seconds = 5\nownership_lease_seconds = 14",
    ] {
        fs::write(
            &config_path,
            format!("route_trivial_local = false\n[database]\n{database}\n"),
        )
        .expect("configuration writes");
        environment.set("TELCHAR_CONFIG", &config_path);
        assert_eq!(
            load(&environment)
                .expect_err("invalid ownership duration rejects")
                .kind(),
            std::io::ErrorKind::InvalidInput
        );
    }

    fs::remove_dir_all(root).expect("fixture removes");
}

#[test]
fn invalid_environment_and_mapping_values_fail_closed() {
    let mut environment = Environment::default();
    let root = fixture_root("invalid-values");
    let mapping_path = root.join("identity.toml");
    fs::write(
        &mapping_path,
        "[credentials.\"unsupported\"]\naudit_subject = \"owner\"\n",
    )
    .expect("mapping file writes");
    environment.set("TELCHAR_IDENTITY_MAPPINGS_FILE", &mapping_path);
    assert_eq!(
        load(&environment)
            .expect_err("unsupported credential rejects")
            .kind(),
        std::io::ErrorKind::InvalidInput
    );

    environment.remove("TELCHAR_IDENTITY_MAPPINGS_FILE");
    environment.set("TELCHAR_IPC_MAX_SESSIONS", "0");
    assert_eq!(
        load(&environment)
            .expect_err("zero session limit rejects")
            .kind(),
        std::io::ErrorKind::InvalidInput
    );

    environment.remove("TELCHAR_IPC_MAX_SESSIONS");
    environment.set(
        "TELCHAR_RUNNING_DISCONNECT_POLICY",
        OsString::from_vec(vec![b'x', 0x80]),
    );
    assert_eq!(
        load(&environment)
            .expect_err("non-Unicode override rejects")
            .kind(),
        std::io::ErrorKind::InvalidInput
    );

    fs::remove_dir_all(root).expect("fixture removes");
}

#[test]
fn producer_affinity_priority_defaults_enabled_and_requires_restart() {
    let mut environment = Environment::default();
    let root = fixture_root("producer-affinity-priority");
    let path = root.join("telchar.toml");
    environment.set("TELCHAR_CONFIG", &path);
    fs::write(&path, "route_trivial_local = false\n").unwrap();
    let default = load(&environment).unwrap();
    assert!(default.producer_affinity_priority());
    fs::write(
        &path,
        "route_trivial_local = false\nproducer_affinity_priority = false\n",
    )
    .unwrap();
    let disabled = load(&environment).unwrap();
    assert!(!disabled.producer_affinity_priority());
    assert!(default.validate_static_ssh_reload(&disabled).is_err());
    fs::remove_dir_all(root).unwrap();
}
