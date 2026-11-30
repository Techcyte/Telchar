//! Admission and configuration contracts for dedicated trivial-local routing.
use nix_worker_protocol::{
    ProtocolSessionLimits, WorkerReader, write_worker_byte_string, write_worker_integer,
};
use std::time::Duration;
use telchar::backend::{BackendKind, BackendTarget};
use telchar::build::{BuildRequest, TrivialBuildReason};
use telchar::service::config::ServiceConfig;

const DRV: &[u8] = b"/nix/store/00000000000000000000000000000000-trivial.drv";
const OUT: &[u8] = b"/nix/store/11111111111111111111111111111111-trivial";

#[test]
fn trivial_classification_agrees_for_stored_and_worker_admission() {
    for (key, value, expected) in [
        (
            "preferLocalBuild",
            "1",
            Some(TrivialBuildReason::PreferLocalBuild),
        ),
        ("preferLocalBuild", "true", None),
        ("preferLocalBuild", "0", None),
        (
            "__json",
            r#"{"preferLocalBuild":true}"#,
            Some(TrivialBuildReason::PreferLocalBuild),
        ),
        ("__json", r#"{"preferLocalBuild":false}"#, None),
        ("__json", r#"{"preferLocalBuild":"1"}"#, None),
        ("__json", "invalid JSON", None),
        ("__structuredAttrs", r#"{"preferLocalBuild":true}"#, None),
    ] {
        let targets =
            [
                BackendTarget::new("local", BackendKind::Local, "x86_64-linux", [] as [&str; 0])
                    .unwrap(),
            ];
        let contents = format!(
            "Derive([(\"out\",\"{}\",\"\",\"\")],[],[],\"x86_64-linux\",\"/bin/sh\",[],[(\"out\",\"{}\"),(\"{key}\",{})])",
            std::str::from_utf8(OUT).unwrap(),
            std::str::from_utf8(OUT).unwrap(),
            serde_json::to_string(value).unwrap()
        );
        let stored =
            BuildRequest::from_stored_derivation(DRV, contents.as_bytes(), &targets).unwrap();
        let mut wire = Vec::new();
        write_worker_integer(&mut wire, 36);
        write_worker_byte_string(&mut wire, DRV);
        write_worker_integer(&mut wire, 1);
        for field in [b"out".as_slice(), OUT, b"", b""] {
            write_worker_byte_string(&mut wire, field);
        }
        write_worker_integer(&mut wire, 0);
        write_worker_byte_string(&mut wire, b"x86_64-linux");
        write_worker_byte_string(&mut wire, b"/bin/sh");
        write_worker_integer(&mut wire, 0);
        write_worker_integer(&mut wire, 2);
        for field in [b"out".as_slice(), OUT, key.as_bytes(), value.as_bytes()] {
            write_worker_byte_string(&mut wire, field);
        }
        write_worker_integer(&mut wire, 0);
        let mut reader = WorkerReader::new(
            wire.as_slice(),
            ProtocolSessionLimits::new(16 * 1024 * 1024, Duration::from_secs(1)),
        );
        reader.read_operation().unwrap();
        let worker = BuildRequest::from_worker_request(
            &reader.complete_build_derivation().unwrap(),
            &targets,
        )
        .unwrap();
        assert_eq!(stored.trivial_reason(), expected, "stored {key}={value}");
        assert_eq!(worker.trivial_reason(), expected, "worker {key}={value}");
        assert_eq!(stored.shared_build_digest(), worker.shared_build_digest());
    }
}

fn config(text: &str) -> std::io::Result<ServiceConfig> {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("service.toml");
    std::fs::write(&path, text).unwrap();
    ServiceConfig::load_from_default(&path)
}
const LOCAL: &str =
    "[backends.local]\nname = 'gateway'\nsystem = 'x86_64-linux'\nmaximum_concurrent_builds = 1\n";

#[test]
fn trivial_local_settings_require_explicit_local_identity_and_bounded_slots() {
    assert!(config(LOCAL).is_err(), "on by default requires a name");
    assert!(config("local_trivial_backend = 'gateway'\n").is_err());
    assert!(config(&format!("local_trivial_backend = 'remote'\n{LOCAL}")).is_err());
    let enabled = config(&format!("local_trivial_backend = 'gateway'\n{LOCAL}")).unwrap();
    assert!(enabled.route_trivial_local());
    assert_eq!(enabled.local_trivial_backend(), Some("gateway"));
    assert_eq!(enabled.local_trivial_slots(), 4);
    for slots in [0, 65_537] {
        assert!(
            config(&format!(
                "local_trivial_backend = 'gateway'\nlocal_trivial_slots = {slots}\n{LOCAL}"
            ))
            .is_err()
        );
    }
    assert!(
        config(&format!(
            "local_trivial_backend = 'gateway'\nlocal_trivial_slots = 65536\n{LOCAL}"
        ))
        .is_ok()
    );
    let disabled = config(&format!("route_trivial_local = false\n{LOCAL}")).unwrap();
    assert!(!disabled.route_trivial_local());
    assert!(enabled.validate_static_ssh_reload(&disabled).is_err());
    let resized = config(&format!(
        "local_trivial_backend = 'gateway'\nlocal_trivial_slots = 8\n{LOCAL}"
    ))
    .unwrap();
    assert!(enabled.validate_static_ssh_reload(&resized).is_err());
    let renamed = config(&format!(
        "route_trivial_local = false\nlocal_trivial_backend = 'other'\n{LOCAL}"
    ))
    .unwrap();
    assert!(disabled.validate_static_ssh_reload(&renamed).is_err());
}

// Exact stored bytes produced by pinned Nix from __structuredAttrs = true.
const STRUCTURED_DRV: &[u8] = br#"Derive([("out","/nix/store/9a33ild07fsvii79xwkrwh3076c2n3dq-t47-structured-admission-probe","","")],[],[],"x86_64-linux","/bin/sh",[],[("__json","{\"builder\":\"/bin/sh\",\"name\":\"t47-structured-admission-probe\",\"preferLocalBuild\":true,\"requiredSystemFeatures\":[\"remote-only\"],\"system\":\"x86_64-linux\"}"),("out","/nix/store/9a33ild07fsvii79xwkrwh3076c2n3dq-t47-structured-admission-probe")])"#;

#[test]
fn real_nix_structured_attributes_preserve_trivial_hint_and_feature_eligibility() {
    let local =
        BackendTarget::new("local", BackendKind::Local, "x86_64-linux", [] as [&str; 0]).unwrap();
    let remote = BackendTarget::new(
        "remote",
        BackendKind::StaticSsh,
        "x86_64-linux",
        ["remote-only"],
    )
    .unwrap();
    let request =
        BuildRequest::from_stored_derivation(DRV, STRUCTURED_DRV, &[local.clone(), remote])
            .unwrap();
    assert_eq!(
        request.trivial_reason(),
        Some(TrivialBuildReason::PreferLocalBuild)
    );
    assert_eq!(request.required_system_features(), &["remote-only"]);
    let mut wire = Vec::new();
    write_worker_integer(&mut wire, 36);
    write_worker_byte_string(&mut wire, DRV);
    write_worker_integer(&mut wire, 1);
    for field in [
        b"out".as_slice(),
        request.expected_outputs()[0].1.as_slice(),
        b"",
        b"",
    ] {
        write_worker_byte_string(&mut wire, field);
    }
    write_worker_integer(&mut wire, 0);
    write_worker_byte_string(&mut wire, b"x86_64-linux");
    write_worker_byte_string(&mut wire, b"/bin/sh");
    write_worker_integer(&mut wire, 0);
    write_worker_integer(&mut wire, request.environment().len() as u64);
    for (key, value) in request.environment() {
        write_worker_byte_string(&mut wire, key);
        write_worker_byte_string(&mut wire, value);
    }
    write_worker_integer(&mut wire, 0);
    let mut reader = WorkerReader::new(
        wire.as_slice(),
        ProtocolSessionLimits::new(16 * 1024 * 1024, Duration::from_secs(1)),
    );
    reader.read_operation().unwrap();
    let worker = BuildRequest::from_worker_request(
        &reader.complete_build_derivation().unwrap(),
        &[
            local.clone(),
            BackendTarget::new(
                "remote",
                BackendKind::StaticSsh,
                "x86_64-linux",
                ["remote-only"],
            )
            .unwrap(),
        ],
    )
    .unwrap();
    assert_eq!(
        worker.required_system_features(),
        request.required_system_features()
    );
    assert_eq!(worker.trivial_reason(), request.trivial_reason());
    assert_eq!(worker.shared_build_digest(), request.shared_build_digest());

    assert!(BuildRequest::from_stored_derivation(DRV, STRUCTURED_DRV, &[local]).is_err());
}

#[test]
fn structured_required_features_reject_invalid_types_duplicates_and_names() {
    let targets =
        [
            BackendTarget::new("local", BackendKind::Local, "x86_64-linux", ["remote-only"])
                .unwrap(),
        ];
    for features in [
        r#""remote-only""#,
        r#"[true]"#,
        r#"["remote-only","remote-only"]"#,
        r#"["bad/name"]"#,
        r#"[""]"#,
    ] {
        let json = format!(r#"{{"requiredSystemFeatures":{features}}}"#);
        let contents = format!(
            "Derive([(\"out\",\"{}\",\"\",\"\")],[],[],\"x86_64-linux\",\"/bin/sh\",[],[(\"out\",\"{}\"),(\"__json\",{})])",
            std::str::from_utf8(OUT).unwrap(),
            std::str::from_utf8(OUT).unwrap(),
            serde_json::to_string(&json).unwrap()
        );
        assert!(
            BuildRequest::from_stored_derivation(DRV, contents.as_bytes(), &targets).is_err(),
            "{features}"
        );
    }
}

#[test]
fn trivial_only_requires_routing_and_exact_local_identity_and_restart() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("service.toml");
    let local = "[backends.local]\nname = 'gateway'\nsystem = 'x86_64-linux'\nmaximum_concurrent_builds = 1\n";
    let load = |header: &str, suffix: &str| {
        std::fs::write(&path, format!("{header}\n{local}{suffix}")).unwrap();
        ServiceConfig::load_from_default(&path)
    };
    let baseline = load("local_trivial_backend = 'gateway'", "").unwrap();
    let explicit_false = load(
        "local_trivial_backend = 'gateway'",
        "trivial_only = false\n",
    )
    .unwrap();
    assert!(baseline.validate_static_ssh_reload(&explicit_false).is_ok());
    let only = load("local_trivial_backend = 'gateway'", "trivial_only = true\n").unwrap();
    assert!(baseline.validate_static_ssh_reload(&only).is_err());
    assert!(only.validate_static_ssh_reload(&baseline).is_err());
    assert!(load("route_trivial_local = false", "trivial_only = true\n").is_err());
    assert!(load("local_trivial_backend = 'other'", "trivial_only = true\n").is_err());
    assert!(
        load(
            "local_trivial_backend = 'gateway'",
            "trivial_only = 'true'\n"
        )
        .is_err()
    );
    assert!(load("route_trivial_local = false", "trivial_only = false\n").is_ok());
}
