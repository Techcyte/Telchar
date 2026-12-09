//! Operator-owned allocation tasks and worker environment contracts.

use super::*;

fn configured_job(root: &std::path::Path, extra: &str) -> std::io::Result<Value> {
    load_service_config(root, "http://nomad.example:4646", None);
    let path = root.join("client.toml");
    let configured = fs::read_to_string(&path).unwrap();
    fs::write(&path, format!("{configured}\n{extra}")).unwrap();
    ServiceConfig::load_with_environment(&path, |_| None)
        .and_then(|config| render_job(&config.nomad_backends()[0], b"sidecar-build"))
}

const COMPLETION: &str = r#"
[backends.nomad.nomad-test.completion_hook]
command = ["/opt/helpers/complete", "--observe"]
timeout_seconds = 10
failure_policy = "continue"

[[backends.nomad.nomad-test.workload_identities]]
name = "artifact_authorization"
audiences = ["artifact-service"]
ttl_seconds = 3600
env = false
file = true
"#;

#[test]
fn completion_hook_and_identities_render_without_changing_callback_identity() {
    let root = fixture_root();
    let plain = configured_job(&root, "").unwrap();
    let job = configured_job(&root, COMPLETION).expect("completion config is accepted");
    let task = &job["Job"]["TaskGroups"][0]["Tasks"][0];
    let identities = task["Identities"].as_array().unwrap();
    assert_eq!(identities.len(), 2);
    assert_eq!(
        identities[0],
        plain["Job"]["TaskGroups"][0]["Tasks"][0]["Identities"][0]
    );
    assert_eq!(
        identities[1],
        serde_json::json!({
            "Name": "artifact_authorization", "Audience": ["artifact-service"],
            "TTL": 3_600_000_000_000_u64, "Env": false, "File": true
        })
    );
    let hook: Value =
        serde_json::from_str(task["Env"]["TELCHAR_COMPLETION_HOOK"].as_str().unwrap()).unwrap();
    assert_eq!(
        hook["command"],
        serde_json::json!(["/opt/helpers/complete", "--observe"])
    );
    assert_eq!(hook["failure_policy"], "continue");
    let inherited = COMPLETION.replace("backends.nomad.nomad-test.", "backends.nomad.");
    assert_eq!(
        configured_job(&root, &inherited).unwrap()["Job"]["TaskGroups"][0]["Tasks"],
        job["Job"]["TaskGroups"][0]["Tasks"]
    );
    assert!(plain["Job"]["TaskGroups"][0]["Tasks"][0]["Env"]["TELCHAR_COMPLETION_HOOK"].is_null());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn completion_configuration_rejects_unbounded_hooks_and_identity_collisions() {
    let root = fixture_root();
    for extra in [
        COMPLETION.replace(
            "failure_policy = \"continue\"",
            "failure_policy = \"ignore\"",
        ),
        COMPLETION.replace("failure_policy = \"continue\"", ""),
        COMPLETION.replace("timeout_seconds = 10", "timeout_seconds = 0"),
        COMPLETION.replace("timeout_seconds = 10", "timeout_seconds = 301"),
        COMPLETION.replace(
            "command = [\"/opt/helpers/complete\", \"--observe\"]",
            "command = []",
        ),
        COMPLETION.replace("artifact_authorization", "telchar_transfer"),
        COMPLETION.replace("artifact_authorization", "bad-name"),
        COMPLETION.replace("ttl_seconds = 3600", "ttl_seconds = 0"),
        COMPLETION.replace("file = true", "file = false"),
        COMPLETION.replace("audiences = [\"artifact-service\"]", "audiences = []"),
    ] {
        assert_eq!(
            configured_job(&root, &extra).unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );
    }
    fs::remove_dir_all(root).unwrap();
}

const SIDECAR: &str = r#"
[backends.nomad.nomad-test.environment]
RUST_LOG = "info,telchar_nomad_worker=debug"
OTEL_EXPORTER_OTLP_ENDPOINT = "http://127.0.0.1:4318"

[[backends.nomad.nomad-test.sidecars]]
name = "telemetry"
driver = "docker"
kill_timeout_seconds = 30

[backends.nomad.nomad-test.sidecars.driver_config]
image = "operator.example/collector:1"
args = ["--config=/local/collector.yaml"]

[backends.nomad.nomad-test.sidecars.environment]
COLLECTOR_LOG_LEVEL = "warn"

[backends.nomad.nomad-test.sidecars.resources]
cpu_mhz = 100
memory_mb = 128
disk_mb = 64

[[backends.nomad.nomad-test.sidecars.templates]]
destination = "local/collector.yaml"
data = "receivers: {}\n"
"#;

#[test]
fn renders_optional_sidecars_and_worker_environment() {
    let root = fixture_root();
    let job = configured_job(&root, SIDECAR).expect("operator tasks configure");
    let group = &job["Job"]["TaskGroups"][0];
    assert_eq!(group["Networks"][0]["Mode"], "bridge");
    let tasks = group["Tasks"].as_array().unwrap();
    assert_eq!(tasks.len(), 2);
    assert_eq!(tasks[0]["Name"], "build");
    assert_eq!(
        tasks[0]["Env"]["RUST_LOG"],
        "info,telchar_nomad_worker=debug"
    );
    assert_eq!(
        tasks[0]["Env"]["OTEL_EXPORTER_OTLP_ENDPOINT"],
        "http://127.0.0.1:4318"
    );
    assert_eq!(tasks[0]["Env"]["TELCHAR_TASK"], "build");
    assert_eq!(tasks[1]["Name"], "telemetry");
    assert_eq!(tasks[1]["Driver"], "docker");
    assert_eq!(
        tasks[1]["Lifecycle"],
        serde_json::json!({"Hook":"prestart","Sidecar":true})
    );
    assert_eq!(tasks[1]["KillTimeout"], 30_000_000_000_u64);
    assert_eq!(tasks[1]["Resources"]["MemoryMB"], 128);
    assert_eq!(tasks[1]["Env"]["COLLECTOR_LOG_LEVEL"], "warn");
    assert!(tasks[1]["Env"]["TELCHAR_TRANSFER_CAPABILITY"].is_null());
    assert_eq!(tasks[1]["Templates"][0]["DestPath"], "local/collector.yaml");
    assert_eq!(tasks[1]["Templates"][0]["EmbeddedTmpl"], "receivers: {}\n");
    assert_eq!(tasks[1]["Templates"][0]["ChangeMode"], "noop");
    let inherited = SIDECAR.replace("backends.nomad.nomad-test.", "backends.nomad.");
    let inherited_job = configured_job(&root, &inherited).unwrap();
    assert_eq!(
        inherited_job["Job"]["TaskGroups"][0]["Tasks"],
        group["Tasks"]
    );
    let plain = configured_job(&root, "").unwrap();
    assert_eq!(
        plain["Job"]["TaskGroups"][0]["Tasks"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(plain["Job"]["TaskGroups"][0]["Networks"].is_null());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn rejects_invalid_sidecars_and_protected_worker_environment() {
    let root = fixture_root();
    for extra in [
        SIDECAR.replace("name = \"telemetry\"", "name = \"build\""),
        SIDECAR.replace("name = \"telemetry\"", "name = \"prestart\""),
        SIDECAR.replace("name = \"telemetry\"", "name = \"connect-proxy-test\""),
        SIDECAR.replace("kill_timeout_seconds = 30", "kill_timeout_seconds = 0"),
        SIDECAR.replace("memory_mb = 128", "memory_mb = 0"),
        SIDECAR.replace("local/collector.yaml", "local/../secrets/token"),
        SIDECAR.replace("local/collector.yaml", "/tmp/collector.yaml"),
        SIDECAR.replace("RUST_LOG =", "TELCHAR_TASK ="),
        SIDECAR.replace("RUST_LOG =", "TRACEPARENT ="),
        SIDECAR.replace("RUST_LOG =", "NOMAD_TOKEN ="),
        SIDECAR.replace("RUST_LOG =", "INVALID-NAME ="),
        SIDECAR.replace("receivers: {}", &"x".repeat(65_537)),
    ] {
        assert_eq!(
            configured_job(&root, &extra).unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );
    }
    let task = SIDECAR
        .split_once("[[backends.nomad.nomad-test.sidecars]]")
        .unwrap()
        .1;
    let duplicate = format!("{SIDECAR}\n[[backends.nomad.nomad-test.sidecars]]{task}");
    assert!(configured_job(&root, &duplicate).is_err());
    let many = (0..9)
        .map(|index| {
            format!(
                "\n[[backends.nomad.nomad-test.sidecars]]{}",
                task.replace("telemetry", &format!("task-{index}"))
            )
        })
        .collect::<String>();
    assert!(configured_job(&root, &many).is_err());
    let large_environment = SIDECAR.replace(
        "COLLECTOR_LOG_LEVEL = \"warn\"",
        &format!("COLLECTOR_LOG_LEVEL = \"{}\"", "x".repeat(4097)),
    );
    assert!(configured_job(&root, &large_environment).is_err());
    fs::remove_dir_all(root).unwrap();
}
