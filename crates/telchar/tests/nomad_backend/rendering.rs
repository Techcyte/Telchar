//! Tests Nomad rendering.

use super::*;

fn producer(backend: &str, location: &str, nar_size: u64) -> telchar::persistence::OutputProducer {
    telchar::persistence::OutputProducer {
        backend_name: backend.to_owned(),
        backend_kind: BackendKind::Nomad,
        location: Some(location.to_owned()),
        nar_size,
    }
}

#[test]
fn speculative_execution_requires_exact_node_in_job_constraints() {
    let root = fixture_root();
    let config = load_nomad_config(&root, "http://127.0.0.1:1", None);
    let request = admitted_request();
    let mut execution =
        BuildExecution::new("speculative-node", &request, Duration::from_secs(60)).unwrap();
    execution.set_required_node("producer-node").unwrap();
    execution.set_producers(vec![producer(config.target().name(), "other-node", 1000)]);
    let job = telchar::nomad::backend::render_job_for_execution(
        &config,
        &execution,
        request.shared_build_key().as_bytes(),
        1,
    )
    .unwrap();
    assert!(job["Job"]["Constraints"].as_array().unwrap().iter().any(
        |constraint| constraint["LTarget"] == "${node.unique.id}"
            && constraint["Operand"] == "="
            && constraint["RTarget"] == "producer-node"
    ));
    assert_eq!(job["Job"]["Priority"], 55);
    assert_eq!(job["Job"]["Affinities"][0]["Weight"], 50);
    assert!(execution.set_required_node("invalid node").is_err());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn execution_locality_weights_nodes_by_nar_bytes_and_bounds_overflow() {
    let root = fixture_root();
    let config = load_nomad_config(&root, "http://127.0.0.1:1", None);
    let request = admitted_request();
    let mut execution =
        BuildExecution::new("weighted-locality", &request, Duration::from_secs(60)).unwrap();
    let backend = config.target().name();
    for (hints, expected) in [
        (
            vec![
                producer(backend, "large", 1000),
                producer(backend, "tiny", 1),
                producer(backend, "tiny", 1),
                producer(backend, "tiny", 1),
            ],
            "large",
        ),
        (
            vec![
                producer(backend, "a", 50),
                producer(backend, "z", 25),
                producer(backend, "z", 25),
            ],
            "z",
        ),
        (
            vec![producer(backend, "z", 50), producer(backend, "a", 50)],
            "z",
        ),
        (
            vec![
                producer(backend, "overflow", u64::MAX),
                producer(backend, "overflow", 1),
                producer(backend, "tiny", 2),
            ],
            "overflow",
        ),
        (
            vec![
                producer(backend, "a", u64::MAX),
                producer(backend, "z", u64::MAX),
                producer(backend, "a", 1),
            ],
            "z",
        ),
        (
            vec![
                producer("foreign", "foreign", u64::MAX),
                producer(backend, "valid", 1),
                producer(backend, "invalid node", u64::MAX),
            ],
            "valid",
        ),
    ] {
        execution.set_producers(hints);
        let job = telchar::nomad::backend::render_job_for_execution(
            &config,
            &execution,
            request.shared_build_key().as_bytes(),
            1,
        )
        .unwrap();
        assert_eq!(job["Job"]["Affinities"][0]["RTarget"], expected);
        assert_eq!(job["Job"]["Affinities"][0]["Weight"], 50);
        assert_eq!(job["Job"]["Priority"], 55);
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn executor_locality_weights_bytes_with_stable_ties_and_bounded_overflow() {
    let root = fixture_root();
    load_service_config(&root, "http://127.0.0.1:1", None);
    let path = root.join("client.toml");
    let first = fs::read_to_string(&path).unwrap();
    fs::write(
        &path,
        format!("{first}\n{}", first.replace("nomad-test", "nomad-other")),
    )
    .unwrap();
    let config = ServiceConfig::load_with_environment(&path, |_| None).unwrap();
    let backends = ConfiguredBackends::new(&config, None).unwrap();
    let names: Vec<_> = backends
        .targets()
        .map(|target| target.name().to_owned())
        .collect();
    let first = &names[0];
    let second = &names[1];
    let executor = backends
        .executor(
            telchar::persistence::Database::connect("postgresql://localhost/unused-locality")
                .unwrap(),
            Arc::new(telchar::shared_build::SharedBuildRegistry::new()),
        )
        .unwrap();
    let request = admitted_request();
    let mut execution =
        BuildExecution::new("weighted-locality", &request, Duration::from_secs(60)).unwrap();
    for (hints, expected) in [
        (
            vec![
                producer(first, "node", 1),
                producer(first, "node", 1),
                producer(first, "node", 1),
                producer(second, "node", 1000),
            ],
            second,
        ),
        (
            vec![
                producer(first, "node", 50),
                producer(second, "node", 25),
                producer(second, "node", 25),
            ],
            first,
        ),
        (
            vec![
                producer(second, "node", u64::MAX),
                producer(second, "node", 1),
                producer(first, "node", 2),
            ],
            second,
        ),
        (
            vec![
                producer(first, "node", u64::MAX),
                producer(second, "node", u64::MAX),
                producer(second, "node", 1),
            ],
            first,
        ),
        (
            vec![producer(second, "node", 50), producer(first, "node", 50)],
            first,
        ),
        (
            vec![telchar::persistence::OutputProducer {
                backend_kind: BackendKind::StaticSsh,
                ..producer(second, "node", u64::MAX)
            }],
            first,
        ),
        (vec![producer("removed", "node", u64::MAX)], first),
        (vec![], first),
    ] {
        execution.set_producers(hints);
        let permit = executor.reserve_build(&execution, &[]).unwrap().unwrap();
        assert_eq!(permit.target().name(), expected);
        let fallback = executor.reserve_build(&execution, &[]).unwrap().unwrap();
        assert_ne!(fallback.target().name(), expected);
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn execution_locality_emits_only_backend_owned_soft_node_affinity() {
    let root = fixture_root();
    let config = load_nomad_config(&root, "http://127.0.0.1:1", None);
    let request = admitted_request();
    let mut execution = BuildExecution::new("locality", &request, Duration::from_secs(60)).unwrap();
    let render = |execution: &BuildExecution<'_>| {
        telchar::nomad::backend::render_job_for_execution(
            &config,
            execution,
            request.shared_build_key().as_bytes(),
            1,
        )
        .unwrap()
    };
    let ordinary = render(&execution);
    execution.set_producers(vec![telchar::persistence::OutputProducer {
        backend_name: config.target().name().to_owned(),
        backend_kind: BackendKind::Nomad,
        location: Some("missing-or-available-node".into()),
        nar_size: 1,
    }]);
    let preferred = render(&execution);
    assert_eq!(
        preferred["Job"]["Affinities"],
        serde_json::json!([{
            "LTarget": "${node.unique.id}", "Operand": "=", "RTarget": "missing-or-available-node", "Weight": 50,
        }])
    );
    assert_eq!(
        preferred["Job"]["Constraints"],
        ordinary["Job"]["Constraints"]
    );
    assert_eq!(preferred["Job"]["ID"], ordinary["Job"]["ID"]);
    assert_eq!(
        preferred["Job"]["TaskGroups"],
        ordinary["Job"]["TaskGroups"]
    );
    execution.set_producers(vec![telchar::persistence::OutputProducer {
        backend_name: "different-backend".into(),
        backend_kind: BackendKind::Nomad,
        location: Some("foreign-node".into()),
        nar_size: 1,
    }]);
    assert_eq!(render(&execution), ordinary);
    for hint in [
        producer(config.target().name(), "invalid node", u64::MAX),
        telchar::persistence::OutputProducer {
            location: None,
            ..producer(config.target().name(), "unused", u64::MAX)
        },
        telchar::persistence::OutputProducer {
            backend_kind: BackendKind::StaticSsh,
            ..producer(config.target().name(), "foreign-kind", u64::MAX)
        },
    ] {
        execution.set_producers(vec![hint]);
        assert_eq!(render(&execution), ordinary);
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn renders_operator_selected_driver_and_stable_backend_bound_job() {
    let name = "rendering::renders_operator_selected_driver_and_stable_backend_bound_job";
    if !telchar_test_support::process::is_child(name) {
        telchar_test_support::process::assert_success(
            telchar_test_support::process::command(name)
                .env(
                    "OTEL_EXPORTER_OTLP_ENDPOINT",
                    "https://otel-http.example.test",
                )
                .env("OTEL_EXPORTER_OTLP_PROTOCOL", "http/protobuf"),
        );
        return;
    }
    let root = fixture_root();
    let config_path = root.join("telchar.toml");
    fs::write(
        &config_path,
        r#"route_trivial_local = false

[[backends.nomad]]
[backends.nomad.nomad-arm]
input_source = "substituters"
input_substitution_timeout_seconds = 17
system = "aarch64-linux"
supported_features = ["big-parallel", "telchar-ci", "telchar-memory"]
maximum_concurrent_builds = 4
endpoint = "http://nomad.example:4646"
namespace = "telchar"
node_pool = "arm-builders"
driver = "raw_exec"
job_name_scope = "telchar-prod"
poll_interval_seconds = 2
runtime_limit_seconds = 3600
transfer_endpoint = "ws://127.0.0.1:17443/callback"

[backends.nomad.nomad-arm.callback_connect]
source_service = "telchar-build-callback"
destination_service = "telchar-callback"
local_bind_port = 17443
sidecar_image = "registry.example/envoy:v1.38.4"

[[backends.nomad.nomad-arm.constraints]]
attribute = "${attr.cpu.arch}"
operator = "="
value = "amd64"

[[backends.nomad.nomad-arm.constraints]]
attribute = "${node.class}"
operator = "="
value = "general"

[backends.nomad.nomad-arm.transfer_authentication]
mode = "workload-identity"
issuer = "http://nomad.example:4646"
jwks_url = "http://nomad.example:4646/.well-known/jwks.json"
audience = "telchar-transfer"

[backends.nomad.nomad-arm.store]
mode = "daemon"
uri = "unix:///nix/var/nix/daemon-socket/socket"

[backends.nomad.nomad-arm.transfer_limits]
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

[backends.nomad.nomad-arm.prestart]
driver = "raw_exec"
timeout_seconds = 120

[backends.nomad.nomad-arm.prestart.resources]
cpu_mhz = 100
memory_mb = 128
memory_max_mb = 256
disk_mb = 256

[backends.nomad.nomad-arm.prestart.driver_config]
command = "/opt/operator/bin/configure-nix"
args = ["/alloc/data/nix"]

[backends.nomad.nomad-arm.resources]
cpu_mhz = 2000
memory_mb = 4096
memory_max_mb = 8192
disk_mb = 16384

[backends.nomad.nomad-arm.priority]
minimum = 40
default = 50
maximum = 60

[[backends.nomad.nomad-arm.resource_profiles]]
name = "ci"
required_feature = "telchar-ci"
cpu_mhz = 4000
memory_mb = 8192
memory_max_mb = 16384
disk_mb = 32768
priority_minimum = 55
priority_default = 60
priority_maximum = 70

[[backends.nomad.nomad-arm.resource_profiles.constraints]]
attribute = "${node.class}"
operator = "="
value = "overflow-aws"

[[backends.nomad.nomad-arm.resource_profiles]]
name = "memory"
required_feature = "telchar-memory"
cpu_mhz = 2000
memory_mb = 32768
disk_mb = 16384
priority_minimum = 45
priority_default = 55
priority_maximum = 65

[backends.nomad.nomad-arm.driver_config]
command = "/opt/telchar/bin/worker"
args = ["--stdio"]
"#,
    )
    .expect("configuration writes");
    fs::set_permissions(&config_path, fs::Permissions::from_mode(0o600))
        .expect("configuration permissions set");
    let config =
        ServiceConfig::load_with_environment(&config_path, |_| None).expect("configuration loads");
    let backend = &config.nomad_backends()[0];

    let first = deterministic_job_name(backend, b"shared-build-key");
    let second = deterministic_job_name(backend, b"shared-build-key");
    let other = deterministic_job_name(backend, b"other-build-key");
    let retry = telchar::nomad::backend::deterministic_job_name_for_attempt(
        backend,
        b"shared-build-key",
        2,
    )
    .expect("retry identity derives");
    assert_eq!(first, second);
    assert_ne!(first, other);
    assert_ne!(first, retry);
    assert!(first.ends_with("-1"));
    assert!(retry.ends_with("-2"));
    assert!(first.starts_with("telchar-prod-"));

    let trace_context = telchar_telemetry::TraceContext::new(
        Some("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01".into()),
        Some("vendor=value".into()),
    )
    .expect("trace context validates");
    let job = telchar::nomad::backend::render_job_with_trace_context(
        backend,
        b"shared-build-key",
        &trace_context,
    )
    .expect("job renders");
    assert_eq!(
        job["Job"]["TaskGroups"][0]["Tasks"][1]["Env"]["TELCHAR_TRANSFER_AUTHENTICATION"],
        "workload-identity"
    );
    assert_eq!(job["Job"]["ID"], first);
    assert_eq!(job["Job"]["Namespace"], "telchar");
    assert_eq!(job["Job"]["NodePool"], "arm-builders");
    assert_eq!(
        job["Job"]["TaskGroups"][0]["Tasks"][1]["Driver"],
        "raw_exec"
    );
    assert_eq!(
        job["Job"]["TaskGroups"][0]["Tasks"][1]["Config"]["command"],
        "/opt/telchar/bin/worker"
    );
    assert_eq!(
        job["Job"]["TaskGroups"][0]["Tasks"][1]["Resources"],
        serde_json::json!({
            "CPU": 2000,
            "MemoryMB": 4096,
            "MemoryMaxMB": 8192,
            "DiskMB": 16384,
        })
    );
    assert_eq!(job["Job"]["Priority"], 50);
    assert_eq!(job["Job"]["Meta"]["telchar_resource_profile"], "default");

    let ci_job =
        telchar::nomad::backend::render_job_for_features(backend, b"ci-build-key", &["telchar-ci"])
            .expect("CI job renders");
    assert_eq!(
        ci_job["Job"]["TaskGroups"][0]["Tasks"][1]["Resources"],
        serde_json::json!({
            "CPU": 4000,
            "MemoryMB": 8192,
            "MemoryMaxMB": 16384,
            "DiskMB": 32768,
        })
    );
    assert_eq!(ci_job["Job"]["Priority"], 60);
    assert_eq!(ci_job["Job"]["Meta"]["telchar_resource_profile"], "ci");
    assert_eq!(
        ci_job["Job"]["Constraints"][2],
        serde_json::json!({
            "LTarget": "${node.class}",
            "Operand": "=",
            "RTarget": "overflow-aws",
        })
    );

    let memory_job = telchar::nomad::backend::render_job_for_features(
        backend,
        b"memory-build-key",
        &["telchar-memory"],
    )
    .expect("memory job renders");
    assert_eq!(
        memory_job["Job"]["TaskGroups"][0]["Tasks"][1]["Resources"],
        serde_json::json!({"CPU": 2000, "MemoryMB": 32768, "DiskMB": 16384})
    );

    assert!(
        telchar::nomad::backend::render_job_for_features(
            backend,
            b"ambiguous-build-key",
            &["telchar-ci", "telchar-memory"],
        )
        .is_err(),
        "multiple resource-profile features must be rejected"
    );
    assert_eq!(job["Job"]["Meta"]["telchar_backend"], "nomad-arm");
    assert_eq!(job["Job"]["Meta"]["telchar_system"], "aarch64-linux");
    assert_eq!(
        job["Job"]["Constraints"],
        serde_json::json!([
            {
                "LTarget": "${attr.cpu.arch}",
                "Operand": "=",
                "RTarget": "amd64",
            },
            {
                "LTarget": "${node.class}",
                "Operand": "=",
                "RTarget": "general",
            },
        ])
    );
    assert_eq!(job["Job"]["TaskGroups"][0]["Tasks"][0]["Name"], "prestart");
    assert_eq!(
        job["Job"]["TaskGroups"][0]["Tasks"][0]["Resources"],
        serde_json::json!({
            "CPU": 100,
            "MemoryMB": 128,
            "MemoryMaxMB": 256,
            "DiskMB": 256,
        })
    );
    assert_eq!(
        job["Job"]["TaskGroups"][0]["Tasks"][0]["Lifecycle"]["Hook"],
        "prestart"
    );
    assert_eq!(
        job["Job"]["TaskGroups"][0]["Tasks"][0]["Lifecycle"]["Sidecar"],
        false
    );
    assert_eq!(
        job["Job"]["TaskGroups"][0]["Tasks"][0]["Config"]["command"],
        "/opt/operator/bin/configure-nix"
    );
    assert_eq!(
        job["Job"]["TaskGroups"][0]["Tasks"][0]["KillTimeout"],
        120_000_000_000_u64
    );
    assert_eq!(job["Job"]["TaskGroups"][0]["Tasks"][1]["Name"], "build");
    assert_eq!(job["Job"]["TaskGroups"][0]["Networks"][0]["Mode"], "bridge");
    let callback_service = &job["Job"]["TaskGroups"][0]["Services"][0];
    assert_eq!(callback_service["Name"], "telchar-build-callback");
    let callback_sidecar = &callback_service["Connect"]["SidecarService"];
    let callback_upstream = &callback_sidecar["Proxy"]["Upstreams"][0];
    assert_eq!(callback_upstream["DestinationName"], "telchar-callback");
    assert_eq!(callback_upstream["LocalBindPort"], 17443);
    assert_eq!(
        callback_service["Connect"]["SidecarTask"]["Config"]["image"],
        "registry.example/envoy:v1.38.4"
    );
    assert!(callback_sidecar["SidecarTask"].is_null());
    assert_eq!(job["Job"]["TaskGroups"][0]["RestartPolicy"]["Attempts"], 0);
    assert_eq!(job["Job"]["TaskGroups"][0]["RestartPolicy"]["Mode"], "fail");
    assert_eq!(
        job["Job"]["TaskGroups"][0]["ReschedulePolicy"]["Attempts"],
        0
    );
    assert_eq!(
        job["Job"]["TaskGroups"][0]["ReschedulePolicy"]["Unlimited"],
        false
    );
    let environment = &job["Job"]["TaskGroups"][0]["Tasks"][1]["Env"];
    assert_eq!(
        environment["TRACEPARENT"],
        "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"
    );
    assert_eq!(environment["TRACESTATE"], "vendor=value");
    assert_eq!(
        environment["OTEL_EXPORTER_OTLP_ENDPOINT"],
        "https://otel-http.example.test"
    );
    assert_eq!(environment["OTEL_EXPORTER_OTLP_PROTOCOL"], "http/protobuf");
    assert_eq!(environment["TELCHAR_BACKEND"], "nomad-arm");
    assert_eq!(environment["TELCHAR_NAMESPACE"], "telchar");
    assert_eq!(environment["TELCHAR_JOB_ID"], first);
    assert_eq!(environment["TELCHAR_TASK"], "build");
    assert_eq!(environment["TELCHAR_TRANSFER_COMPRESSION"], "zstd");
    assert_eq!(environment["TELCHAR_INPUT_SOURCE"], "substituters");
    assert_eq!(
        environment["TELCHAR_INPUT_SUBSTITUTION_TIMEOUT_SECONDS"],
        "17"
    );
    assert_eq!(
        environment["TELCHAR_SHARED_BUILD_DIGEST"],
        URL_SAFE_NO_PAD.encode(Sha256::digest(b"shared-build-key"))
    );
    assert_eq!(
        environment["TELCHAR_TRANSFER_ENDPOINT"],
        "ws://127.0.0.1:17443/callback"
    );
    assert_eq!(
        job["Job"]["TaskGroups"][0]["Tasks"][1]["Env"]["TELCHAR_NIX_STORE_URI"],
        "unix:///nix/var/nix/daemon-socket/socket"
    );
    assert_eq!(
        job["Job"]["TaskGroups"][0]["Tasks"][1]["Env"]["TELCHAR_TRANSFER_CHUNK_BYTES"],
        "262144"
    );
    assert_eq!(environment["TELCHAR_MAXIMUM_MANIFEST_BYTES"], "1048576");
    assert_eq!(environment["TELCHAR_TRANSFER_IDLE_TIMEOUT_SECONDS"], "30");
    assert_eq!(
        environment["TELCHAR_OUTPUT_COLLECTION_TIMEOUT_SECONDS"],
        "300"
    );
    assert_eq!(
        environment["TELCHAR_MAXIMUM_CONNECTION_LIFETIME_SECONDS"],
        "3600"
    );
    let identity = &job["Job"]["TaskGroups"][0]["Tasks"][1]["Identities"][0];
    assert_eq!(identity["Name"], "telchar_transfer");
    assert_eq!(identity["Env"], true);
    assert_eq!(identity["File"], false);
    assert_eq!(identity["Audience"][0], "telchar-transfer");
    assert_eq!(identity["TTL"], 3_600_000_000_000_u64);
    assert!(job["Job"]["TaskGroups"][0]["Tasks"][1]["Identity"].is_null());

    let configured = fs::read_to_string(&config_path).expect("configuration reads");
    for invalid_config in [
        configured.replace("minimum = 40", "minimum = 0"),
        configured.replace(
            "required_feature = \"telchar-memory\"",
            "required_feature = \"telchar-ci\"",
        ),
        configured.replace(
            "required_feature = \"telchar-memory\"",
            "required_feature = \"unadvertised\"",
        ),
    ] {
        fs::write(&config_path, invalid_config).expect("invalid configuration writes");
        assert!(
            ServiceConfig::load_with_environment(&config_path, |_| None).is_err(),
            "invalid resource profile configuration must fail"
        );
    }

    fs::remove_dir_all(root).expect("fixture removes");
}

#[test]
fn renders_short_lived_hmac_capability_without_backend_secret() {
    let root = fixture_root();
    let secret_path = root.join("transfer.key");
    fs::write(&secret_path, "backend-signing-secret\n").expect("secret writes");
    fs::set_permissions(&secret_path, fs::Permissions::from_mode(0o600))
        .expect("secret permissions set");
    let config_path = root.join("telchar.toml");
    fs::write(
        &config_path,
        format!(
            r#"route_trivial_local = false

[[backends.nomad]]
[backends.nomad.nomad-hmac]
system = "x86_64-linux"
maximum_concurrent_builds = 1
endpoint = "http://nomad.example:4646"
namespace = "telchar"
driver = "raw_exec"
job_name_scope = "telchar-test"
poll_interval_seconds = 1
runtime_limit_seconds = 60
transfer_endpoint = "ws://telchar.example:7443"

[backends.nomad.nomad-hmac.transfer_authentication]
mode = "hmac"
key_id = "primary"
secret_file = {secret_path:?}

[backends.nomad.nomad-hmac.store]
mode = "daemon"
uri = "unix:///nix/var/nix/daemon-socket/socket"

[backends.nomad.nomad-hmac.transfer_limits]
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

[backends.nomad.nomad-hmac.resources]
cpu_mhz = 1000
memory_mb = 512
disk_mb = 1024

[backends.nomad.nomad-hmac.driver_config]
command = "/opt/telchar/bin/worker"
"#
        ),
    )
    .expect("configuration writes");
    fs::set_permissions(&config_path, fs::Permissions::from_mode(0o600))
        .expect("configuration permissions set");
    let config =
        ServiceConfig::load_with_environment(&config_path, |_| None).expect("configuration loads");

    let job =
        render_job(&config.nomad_backends()[0], b"shared-build-key").expect("HMAC job renders");
    let environment = &job["Job"]["TaskGroups"][0]["Tasks"][0]["Env"];
    assert_eq!(environment["TELCHAR_TRANSFER_AUTHENTICATION"], "hmac");
    assert!(environment["TELCHAR_BACKEND"].is_null());
    assert!(environment["TELCHAR_NAMESPACE"].is_null());
    assert!(environment["TELCHAR_JOB_ID"].is_null());
    assert!(environment["TELCHAR_SHARED_BUILD_DIGEST"].is_null());
    assert!(environment["TELCHAR_TASK"].is_null());
    let capability = environment["TELCHAR_TRANSFER_CAPABILITY"]
        .as_str()
        .expect("capability is rendered");
    let (encoded_claims, encoded_signature) = capability
        .split_once('.')
        .expect("capability has claims and signature");
    let claims: Value = serde_json::from_slice(
        &URL_SAFE_NO_PAD
            .decode(encoded_claims)
            .expect("claims decode"),
    )
    .expect("claims parse");
    assert_eq!(claims["version"], 1);
    assert_eq!(claims["key_id"], "primary");
    assert_eq!(claims["backend"], "nomad-hmac");
    assert_eq!(claims["namespace"], "telchar");
    assert_eq!(
        claims["job_id"],
        deterministic_job_name(&config.nomad_backends()[0], b"shared-build-key")
    );
    assert_eq!(
        claims["shared_build_digest"],
        URL_SAFE_NO_PAD.encode(Sha256::digest(b"shared-build-key"))
    );
    assert!(claims["allocation_id"].is_null());
    assert!(
        claims["request_key"]
            .as_str()
            .is_some_and(|key| !key.is_empty())
    );
    assert!(
        claims["expires_at"].as_u64().expect("expiry is numeric")
            > claims["issued_at"].as_u64().expect("issue time is numeric")
    );
    let mut verifier = Hmac::<Sha256>::new_from_slice(b"backend-signing-secret\n")
        .expect("fixture signing key is valid");
    verifier.update(encoded_claims.as_bytes());
    verifier
        .verify_slice(
            &URL_SAFE_NO_PAD
                .decode(encoded_signature)
                .expect("signature decodes"),
        )
        .expect("capability signature verifies");
    assert!(!capability.contains("backend-signing-secret"));
    assert!(job["Job"]["TaskGroups"][0]["Tasks"][0]["Identity"].is_null());

    let retry_job = telchar::nomad::backend::render_job_for_features_at_attempt(
        &config.nomad_backends()[0],
        b"shared-build-key",
        &[] as &[&str],
        2,
    )
    .expect("retry HMAC job renders");
    let retry_capability =
        retry_job["Job"]["TaskGroups"][0]["Tasks"][0]["Env"]["TELCHAR_TRANSFER_CAPABILITY"]
            .as_str()
            .expect("retry capability is rendered");
    let (retry_claims, retry_signature) = retry_capability
        .split_once('.')
        .expect("retry capability has claims and signature");
    let mut verifier = Hmac::<Sha256>::new_from_slice(b"backend-signing-secret\n")
        .expect("fixture signing key is valid");
    verifier.update(retry_claims.as_bytes());
    verifier
        .verify_slice(
            &URL_SAFE_NO_PAD
                .decode(retry_signature)
                .expect("retry signature decodes"),
        )
        .expect("retry capability signature verifies");
    let retry_claims: Value = serde_json::from_slice(
        &URL_SAFE_NO_PAD
            .decode(retry_claims)
            .expect("retry claims decode"),
    )
    .expect("retry claims parse");
    assert_eq!(retry_claims["job_id"], retry_job["Job"]["ID"]);
    assert_ne!(retry_claims["nonce"], claims["nonce"]);

    fs::remove_dir_all(root).expect("fixture removes");
}

#[test]
fn producer_priority_is_once_capped_by_selected_profile_and_can_be_disabled() {
    for (setting, priority_table, expected) in [
        ("", "", 55),
        ("producer_affinity_priority = false\n", "", 50),
        (
            "",
            "[backends.nomad.nomad-test.priority]\nminimum = 40\ndefault = 60\nmaximum = 62\n",
            62,
        ),
        (
            "",
            "[backends.nomad.nomad-test.priority]\nminimum = 50\ndefault = 98\nmaximum = 100\n",
            100,
        ),
        (
            "",
            "[backends.nomad.nomad-test.priority]\nminimum = 50\ndefault = 50\nmaximum = 50\n",
            50,
        ),
    ] {
        let root = fixture_root();
        load_service_config(&root, "http://127.0.0.1:1", None);
        let path = root.join("client.toml");
        let original = fs::read_to_string(&path).unwrap();
        fs::write(&path, format!("{setting}{original}\n{priority_table}")).unwrap();
        let service = ServiceConfig::load_with_environment(&path, |_| None).unwrap();
        let config = &service.nomad_backends()[0];
        let request = admitted_request();
        let mut execution =
            BuildExecution::new("priority", &request, Duration::from_secs(60)).unwrap();
        for hints in [
            vec![],
            vec![producer("foreign", "valid", 1)],
            vec![producer(config.target().name(), "invalid node", 1)],
        ] {
            execution.set_producers(hints);
            let job =
                telchar::nomad::backend::render_job_for_execution(config, &execution, b"key", 1)
                    .unwrap();
            assert_eq!(job["Job"]["Priority"], config.priority().default());
            assert!(job["Job"]["Affinities"].is_null());
        }
        execution.set_producers(vec![producer(config.target().name(), "node", 1); 20]);
        let job = telchar::nomad::backend::render_job_for_execution(config, &execution, b"key", 1)
            .unwrap();
        assert_eq!(job["Job"]["Priority"], expected);
        assert_eq!(job["Job"]["Affinities"][0]["Weight"], 50);
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn producer_queue_hint_is_advisory_and_disableable_without_capacity_reservation() {
    for enabled in [true, false] {
        let root = fixture_root();
        load_service_config(&root, "http://127.0.0.1:1", None);
        let path = root.join("client.toml");
        let original = fs::read_to_string(&path).unwrap();
        fs::write(
            &path,
            format!("producer_affinity_priority = {enabled}\n{original}"),
        )
        .unwrap();
        let service = ServiceConfig::load_with_environment(&path, |_| None).unwrap();
        let backends = ConfiguredBackends::new(&service, None).unwrap();
        let executor = backends
            .executor(
                telchar::persistence::Database::connect("postgresql://localhost/unused-locality")
                    .unwrap(),
                Arc::new(telchar::shared_build::SharedBuildRegistry::new()),
            )
            .unwrap();
        let request = admitted_request();
        let mut execution =
            BuildExecution::new("queue", &request, Duration::from_secs(60)).unwrap();
        for (backend, location, expected) in [
            ("nomad-test", "valid-node", enabled),
            ("nomad-test", "invalid node", false),
            ("deleted-backend", "valid-node", false),
        ] {
            execution.set_producers(vec![producer(backend, location, 1)]);
            let available = executor.producer_affinity_available(&execution);
            assert_eq!(available(), expected);
            // A busy preferred backend is still soft affinity, and evaluating it never takes a slot.
            let permit = executor.reserve_build(&execution, &[]).unwrap().unwrap();
            assert_eq!(available(), expected);
            drop(permit);
        }
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn producer_priority_uses_feature_selected_profile_not_backend_default() {
    let root = fixture_root();
    load_service_config(&root, "http://127.0.0.1:1", None);
    let path = root.join("client.toml");
    let original = fs::read_to_string(&path).unwrap().replace(
        "maximum_concurrent_builds = 1",
        "maximum_concurrent_builds = 1\nsupported_features = [\"telchar-ci\"]",
    );
    fs::write(
        &path,
        format!(
            r#"{original}
[[backends.nomad.nomad-test.resource_profiles]]
name = "ci"
required_feature = "telchar-ci"
cpu_mhz = 1000
memory_mb = 512
disk_mb = 1024
priority_minimum = 60
priority_default = 70
priority_maximum = 72
"#
        ),
    )
    .unwrap();
    let service = ServiceConfig::load_with_environment(&path, |_| None).unwrap();
    let config = &service.nomad_backends()[0];
    let request = telchar::build::BuildRequest::from_stored_derivation(
        b"/nix/store/22222222222222222222222222222222-profile.drv",
        br#"Derive([("out","/nix/store/11111111111111111111111111111111-profile","","")],[],[],"x86_64-linux","/bin/sh",[],[("out","/nix/store/11111111111111111111111111111111-profile"),("requiredSystemFeatures","telchar-ci")])"#,
        std::slice::from_ref(config.target()),
    ).unwrap();
    let mut execution = BuildExecution::new("profile", &request, Duration::from_secs(60)).unwrap();
    execution.set_producers(vec![producer(config.target().name(), "node", 10); 3]);
    let job =
        telchar::nomad::backend::render_job_for_execution(config, &execution, b"key", 1).unwrap();
    assert_eq!(job["Job"]["Priority"], 72);
    fs::remove_dir_all(root).unwrap();
}
