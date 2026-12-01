//! Configuration and bounded command contract for synchronous output processing.

use std::fs;
use std::time::Duration;
use telchar::service::{config::ServiceConfig, output_hook::OutputHook};

#[test]
fn output_hook_configuration_defaults_bounds_and_reload_rejection() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("config.toml");
    fs::write(&path, "route_trivial_local = false\n").unwrap();
    let disabled = ServiceConfig::load_from_default(&path).unwrap();
    assert!(disabled.output_hook().is_none());
    for settings in [
        "executable = \"relative\"",
        "executable = \"/bin/true\"\ntimeout_seconds = 0",
        "executable = \"/bin/true\"\nmaximum_input_bytes = 0",
        "executable = \"/bin/true\"\nwait = true",
    ] {
        fs::write(
            &path,
            format!("route_trivial_local = false\n[output_hook]\n{settings}\n"),
        )
        .unwrap();
        assert!(
            ServiceConfig::load_from_default(&path).is_err(),
            "{settings}"
        );
    }
    fs::write(&path, "route_trivial_local = false\n[output_hook]\nexecutable = \"/bin/sh\"\narguments = [\"-c\", \"cat >/dev/null\"]\ntimeout_seconds = 1\nmaximum_input_bytes = 1024\n").unwrap();
    let enabled = ServiceConfig::load_from_default(&path).unwrap();
    enabled
        .output_hook()
        .unwrap()
        .run(&["/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-out".into()])
        .unwrap();
    assert!(disabled.validate_static_ssh_reload(&enabled).is_err());
    assert!(enabled.validate_static_ssh_reload(&disabled).is_err());
    assert!(enabled.validate_static_ssh_reload(&enabled).is_ok());
    fs::write(
        &path,
        "route_trivial_local = false\n[output_hook]\nexecutable = \"/bin/false\"\n",
    )
    .unwrap();
    assert!(
        enabled
            .validate_static_ssh_reload(&ServiceConfig::load_from_default(&path).unwrap())
            .is_err()
    );
}

#[test]
fn output_hook_passes_json_as_data_and_enforces_input_bound() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("input.json");
    let hook = OutputHook::new(
        "/bin/sh",
        ["-c", "cat > \"$1\"", "hook", path.to_str().unwrap()],
        Duration::from_secs(1),
        1024,
    )
    .unwrap();
    let outputs = vec!["literal $(exit 7) and spaces".to_owned()];
    hook.run(&outputs).unwrap();
    assert_eq!(
        serde_json::from_slice::<Vec<String>>(&fs::read(path).unwrap()).unwrap(),
        outputs
    );
    assert!(hook.run(&["x".repeat(1024)]).is_err());
    assert!(hook.run(&[]).is_err());
}
