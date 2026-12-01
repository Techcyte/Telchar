//! Tests explicit terminal history retention policy.

use telchar::service::config::ServiceConfig;

fn load(contents: &str) -> std::io::Result<ServiceConfig> {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("service.toml");
    std::fs::write(&path, contents).unwrap();
    ServiceConfig::load_with_environment(&path, |_| None)
}

#[test]
fn history_policy_is_disabled_until_explicitly_configured() {
    assert!(
        load("route_trivial_local = false\n")
            .unwrap()
            .history_retention()
            .is_none()
    );
    let config = load("route_trivial_local = false\n[history_retention]\nretention_days = 7\nmaximum_builds = 8\ndestination = '/var/lib/telchar/history'\n").unwrap();
    let policy = config.history_retention().unwrap();
    assert_eq!(policy.retention.as_secs(), 7 * 86400);
    assert_eq!(policy.maximum_builds, 8);
    assert_eq!(policy.maximum_snapshot_bytes, 67108864);
    assert!(policy.destination.is_some());
    assert!(
        load(
            "route_trivial_local = false\n[history_retention]\nretention_days = 7\ndiscard = true\n"
        )
        .unwrap()
        .history_retention()
        .is_some()
    );
    for contents in [
        "retention_days = 0\ndiscard = true",
        "retention_days = 7",
        "retention_days = 7\ndiscard = true\ndestination = '/tmp/history'",
        "retention_days = 7\ndestination = 'relative'",
        "retention_days = 7\ndiscard = true\nmaximum_builds = 257",
    ] {
        assert!(
            load(&format!(
                "route_trivial_local = false\n[history_retention]\n{contents}\n"
            ))
            .is_err(),
            "{contents}"
        );
    }
}

#[test]
fn original_capture_and_snapshot_limit_are_strict_and_startup_bound() {
    let default = load("route_trivial_local=false").unwrap();
    assert!(default.retain_original_derivations());
    let disabled = load("route_trivial_local=false\nretain_original_derivations=false").unwrap();
    assert!(!disabled.retain_original_derivations());
    assert!(default.validate_static_ssh_reload(&disabled).is_err());
    assert!(load("retain_original_derivations='false'").is_err());
    let prefix = "route_trivial_local=false\n[history_retention]\nretention_days=1\ndiscard=true\n";
    let custom = load(&format!("{prefix}maximum_snapshot_bytes=12345")).unwrap();
    assert_eq!(
        custom.history_retention().unwrap().maximum_snapshot_bytes,
        12345
    );
    for value in ["0", "-1", "18446744073709551615", "'64MiB'", "1.5"] {
        assert!(
            load(&format!("{prefix}maximum_snapshot_bytes={value}")).is_err(),
            "{value}"
        );
    }
}
