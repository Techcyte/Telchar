//! Gateway output-substitution configuration and recipe policy.
use telchar::backend::{BackendKind, BackendTarget};
use telchar::build::BuildRequest;
use telchar::service::config::{OutputSubstitution, ServiceConfig};

#[test]
fn output_substitution_is_strict_defaults_force_on_and_requires_restart() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("config.toml");
    std::fs::write(&path, "route_trivial_local = false\n").unwrap();
    let default = ServiceConfig::load_with_environment(&path, |_| None).unwrap();
    assert_eq!(default.output_substitution(), OutputSubstitution::ForceOn);
    for (name, policy) in [
        ("force_on", OutputSubstitution::ForceOn),
        ("passthru", OutputSubstitution::Passthru),
        ("force_off", OutputSubstitution::ForceOff),
    ] {
        std::fs::write(
            &path,
            format!("route_trivial_local = false\noutput_substitution = '{name}'\n"),
        )
        .unwrap();
        let config = ServiceConfig::load_with_environment(&path, |_| None).unwrap();
        assert_eq!(config.output_substitution(), policy);
        if policy != OutputSubstitution::ForceOn {
            assert!(default.validate_static_ssh_reload(&config).is_err());
        }
    }
    for value in ["'on'", "true", "'force-on'"] {
        std::fs::write(&path, format!("output_substitution = {value}\n")).unwrap();
        assert!(ServiceConfig::load_with_environment(&path, |_| None).is_err());
    }
}

#[test]
fn passthru_honors_flat_and_structured_allow_substitutes_without_changing_identity() {
    let targets =
        [
            BackendTarget::new("local", BackendKind::Local, "x86_64-linux", [] as [&str; 0])
                .unwrap(),
        ];
    for (entry, allowed) in [
        ("", true),
        (r#",("allowSubstitutes","0")"#, false),
        (r#",("allowSubstitutes","1")"#, true),
        (r#",("__json","{\"allowSubstitutes\":false}")"#, false),
        (r#",("__json","{\"allowSubstitutes\":true}")"#, true),
        (r#",("__json","{}")"#, true),
    ] {
        let drv = format!(
            r#"Derive([("out","/nix/store/11111111111111111111111111111111-policy","","")],[],[],"x86_64-linux","/bin/sh",[],[("out","/nix/store/11111111111111111111111111111111-policy"){entry}])"#
        );
        let request = BuildRequest::from_stored_derivation(
            b"/nix/store/22222222222222222222222222222222-policy.drv",
            drv.as_bytes(),
            &targets,
        )
        .unwrap();
        let digest = request.shared_build_digest();
        assert_eq!(request.allow_substitutes().unwrap(), allowed);
        assert!(OutputSubstitution::ForceOn.allows_fetch(&request).unwrap());
        assert!(!OutputSubstitution::ForceOff.allows_fetch(&request).unwrap());
        assert_eq!(
            OutputSubstitution::Passthru.allows_fetch(&request).unwrap(),
            allowed
        );
        assert_eq!(request.shared_build_digest(), digest);
    }
}

#[test]
fn malformed_structured_allow_substitutes_cannot_silently_enable_passthru_fetch() {
    let targets =
        [
            BackendTarget::new("local", BackendKind::Local, "x86_64-linux", [] as [&str; 0])
                .unwrap(),
        ];
    let drv = br#"Derive([("out","/nix/store/11111111111111111111111111111111-policy","","")],[],[],"x86_64-linux","/bin/sh",[],[("out","/nix/store/11111111111111111111111111111111-policy"),("__json","{\"allowSubstitutes\":\"false\"}")])"#;
    let request = BuildRequest::from_stored_derivation(
        b"/nix/store/22222222222222222222222222222222-policy.drv",
        drv,
        &targets,
    )
    .unwrap();
    assert!(OutputSubstitution::Passthru.allows_fetch(&request).is_err());
    assert!(OutputSubstitution::ForceOn.allows_fetch(&request).unwrap());
    assert!(!OutputSubstitution::ForceOff.allows_fetch(&request).unwrap());
}

#[test]
fn executor_options_control_only_assigned_build_substitution_and_never_identity() {
    for (policy, substitutes, always) in [
        (OutputSubstitution::ForceOn, true, b"true".as_slice()),
        (OutputSubstitution::Passthru, true, b"false".as_slice()),
        (OutputSubstitution::ForceOff, false, b"false".as_slice()),
    ] {
        let options = policy.worker_options();
        assert_eq!(options.use_substitutes, substitutes);
        assert_eq!(
            options
                .overrides
                .iter()
                .find(|(name, _)| name == b"always-allow-substitutes")
                .unwrap()
                .1,
            always
        );
        assert_eq!(options.overrides.len(), 3);
        for key in [b"builders".as_slice(), b"post-build-hook".as_slice()] {
            assert!(
                options
                    .overrides
                    .iter()
                    .find(|(name, _)| name == key)
                    .unwrap()
                    .1
                    .is_empty()
            );
        }
    }
}
