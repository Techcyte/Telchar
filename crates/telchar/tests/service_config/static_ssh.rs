//! Tests static ssh configuration.

use super::*;

#[test]
fn loads_multiple_named_ssh_pools_with_cascading_static_host_overrides() {
    let mut environment = Environment::default();
    let root = fixture_root("cascading-static-ssh");
    let identity_file = root.join("builder-key");
    let known_hosts_file = root.join("known-hosts");
    let ssh_program = root.join("ssh");
    fs::write(&identity_file, "private-key").expect("identity writes");
    fs::set_permissions(&identity_file, fs::Permissions::from_mode(0o600))
        .expect("identity permissions set");
    fs::write(&known_hosts_file, "builder.example ssh-ed25519 AAAA\n").expect("known hosts writes");
    fs::write(&ssh_program, "#!/bin/sh\nexit 1\n").expect("SSH program writes");
    fs::set_permissions(&ssh_program, fs::Permissions::from_mode(0o755))
        .expect("SSH program permissions set");
    let config_path = root.join("telchar.toml");
    fs::write(
        &config_path,
        format!(
            r#"route_trivial_local = false

[[backends.ssh]]
system = "x86_64-linux"
maximum_concurrent_builds = 1
maximum_connections = 3
input_source = "substituters"
input_substitution_timeout_seconds = 17
ssh_user = "telchar"
identity_file = "{}"
known_hosts_file = "{}"
ssh_program = "{}"

[backends.ssh.consul]
source = "static"
maximum_connections = 4
input_substitution_timeout_seconds = 19
supported_features = ["kvm"]

[backends.ssh.consul.host_1]
address = "builder-1.example"
maximum_connections = 1
input_source = "gateway"
selection_priority = 9

[backends.ssh.consul.host_2]
address = "builder-2.example"
port = 2222
system = "aarch64-linux"
maximum_concurrent_builds = 4

[backends.ssh.other]
source = "static"

[backends.ssh.other.host]
address = "builder-3.example"
"#,
            identity_file.display(),
            known_hosts_file.display(),
            ssh_program.display(),
        ),
    )
    .expect("configuration writes");
    environment.set("TELCHAR_CONFIG", &config_path);

    let config = load(&environment).expect("configuration loads");
    let backends = config.static_ssh_backends();
    assert_eq!(backends.len(), 3);
    assert_eq!(backends[0].target().name(), "consul.host_1");
    assert_eq!(backends[0].target().system(), "x86_64-linux");
    assert_eq!(backends[0].target().features(), ["kvm"]);
    assert_eq!(backends[0].destination(), "telchar@builder-1.example");
    assert_eq!(backends[0].maximum_concurrent_builds(), 1);
    assert_eq!(backends[0].target().selection_priority(), 9);
    assert_eq!(backends[1].target().name(), "consul.host_2");
    assert_eq!(backends[1].target().system(), "aarch64-linux");
    assert_eq!(backends[1].port(), 2222);
    assert_eq!(backends[1].maximum_concurrent_builds(), 4);
    assert_eq!(backends[1].target().selection_priority(), 1);
    assert_eq!(backends[2].target().name(), "other.host");
    assert_eq!(backends[0].maximum_connections(), 1);
    assert_eq!(backends[1].maximum_connections(), 4);
    assert_eq!(backends[2].maximum_connections(), 3);
    use telchar::service::config::InputSource;
    assert_eq!(backends[0].input_source(), InputSource::Gateway);
    assert_eq!(backends[1].input_source(), InputSource::Substituters);
    assert_eq!(backends[0].input_substitution_timeout().as_secs(), 19);
    assert_eq!(backends[2].input_substitution_timeout().as_secs(), 17);
    let valid = fs::read_to_string(&config_path).unwrap();
    for value in ["0", "604801"] {
        fs::write(
            &config_path,
            valid.replace(
                "input_substitution_timeout_seconds = 17",
                &format!("input_substitution_timeout_seconds = {value}"),
            ),
        )
        .unwrap();
        assert!(load(&environment).is_err());
    }
    fs::write(
        &config_path,
        valid.replace(
            "input_source = \"substituters\"",
            "input_source = \"invalid\"",
        ),
    )
    .unwrap();
    assert!(load(&environment).is_err());
    for limit in [0, 65_537] {
        for inherited in [1, 3, 4] {
            fs::write(
                &config_path,
                valid.replace(
                    &format!("maximum_connections = {inherited}"),
                    &format!("maximum_connections = {limit}"),
                ),
            )
            .unwrap();
            assert!(
                load(&environment).is_err(),
                "invalid connection limit at every inheritance level"
            );
        }
    }

    fs::remove_dir_all(root).expect("fixture removes");
}

#[test]
fn rejects_ssh_pool_that_mixes_consul_source_with_static_hosts() {
    let mut environment = Environment::default();
    let root = fixture_root("mixed-ssh-source");
    let config_path = root.join("telchar.toml");
    fs::write(
        &config_path,
        r#"route_trivial_local = false

[[backends.ssh]]

[backends.ssh.any_name]
source = "consul"
endpoint = "http://127.0.0.1:8500"
service = "telchar-ssh-builder"

[backends.ssh.any_name.host_1]
address = "builder.example"
"#,
    )
    .expect("configuration writes");
    environment.set("TELCHAR_CONFIG", &config_path);

    assert_eq!(
        load(&environment)
            .expect_err("mixed inventory rejects")
            .kind(),
        std::io::ErrorKind::InvalidInput
    );

    fs::remove_dir_all(root).expect("fixture removes");
}

#[test]
fn loads_static_ssh_backend_with_fixed_credentials_and_pinned_host_keys() {
    let mut environment = Environment::default();
    let root = fixture_root("static-ssh");
    let identity_file = root.join("builder-key");
    let known_hosts_file = root.join("known-hosts");
    let ssh_program = root.join("ssh");
    fs::write(&identity_file, "private-key").expect("identity writes");
    fs::set_permissions(&identity_file, fs::Permissions::from_mode(0o600))
        .expect("identity permissions set");
    fs::write(&known_hosts_file, "builder.example ssh-ed25519 AAAA\n").expect("known hosts writes");
    fs::write(&ssh_program, "#!/bin/sh\nexit 1\n").expect("SSH program writes");
    fs::set_permissions(&ssh_program, fs::Permissions::from_mode(0o755))
        .expect("SSH program permissions set");
    let config_path = root.join("telchar.toml");
    fs::write(
        &config_path,
        format!(
            r#"route_trivial_local = false

[[backends.ssh]]
system = "aarch64-darwin"
supported_features = ["apple-virt", "big-parallel"]
maximum_concurrent_builds = 4
ready_check_interval_seconds = 600
unavailable_check_interval_seconds = 30
ssh_user = "telchar-builder"
identity_file = "{}"
known_hosts_file = "{}"
ssh_program = "{}"

[backends.ssh.darwin]
source = "static"

[backends.ssh.darwin.builder]
address = "builder.example"
"#,
            identity_file.display(),
            known_hosts_file.display(),
            ssh_program.display()
        ),
    )
    .expect("configuration writes");
    environment.set("TELCHAR_CONFIG", &config_path);

    let config = load(&environment).expect("configuration loads");
    let backend = config
        .static_ssh_backends()
        .first()
        .expect("static SSH backend exists");

    assert_eq!(backend.target().name(), "darwin.builder");
    assert_eq!(backend.target().kind(), BackendKind::StaticSsh);
    assert_eq!(backend.target().system(), "aarch64-darwin");
    assert_eq!(backend.target().features(), ["apple-virt", "big-parallel"]);
    assert_eq!(backend.maximum_concurrent_builds(), 4);
    assert_eq!(backend.maximum_connections(), 2);
    assert_eq!(backend.ready_check_interval().as_secs(), 600);
    assert_eq!(backend.unavailable_check_interval().as_secs(), 30);
    assert_eq!(backend.destination(), "telchar-builder@builder.example");
    assert_eq!(backend.identity_file(), identity_file);
    assert_eq!(backend.known_hosts_file(), known_hosts_file);
    assert_eq!(backend.ssh_program(), ssh_program);

    fs::remove_dir_all(root).expect("fixture removes");
}

#[test]
fn reload_accepts_static_ssh_inventory_additions_and_removals() {
    let mut environment = Environment::default();
    let root = fixture_root("static-ssh-reload");
    let identity_file = root.join("builder-key");
    let known_hosts_file = root.join("known-hosts");
    let ssh_program = root.join("ssh");
    fs::write(&identity_file, "private-key").expect("identity writes");
    fs::set_permissions(&identity_file, fs::Permissions::from_mode(0o600))
        .expect("identity permissions set");
    fs::write(&known_hosts_file, "builder.example ssh-ed25519 AAAA\n").expect("known hosts writes");
    fs::write(&ssh_program, "#!/bin/sh\nexit 1\n").expect("SSH program writes");
    fs::set_permissions(&ssh_program, fs::Permissions::from_mode(0o755))
        .expect("SSH program permissions set");
    let config_path = root.join("telchar.toml");
    let backend = |name: &str, capacity: usize| {
        format!(
            "[[backends.ssh]]\nmaximum_concurrent_builds = {capacity}\nidentity_file = \"{}\"\nknown_hosts_file = \"{}\"\nssh_program = \"{}\"\n[backends.ssh.pool]\nsource = \"static\"\n[backends.ssh.pool.{name}]\naddress = \"{name}\"\n",
            identity_file.display(),
            known_hosts_file.display(),
            ssh_program.display()
        )
    };
    fs::write(
        &config_path,
        format!("route_trivial_local = false\n{}", backend("builder-a", 1)),
    )
    .expect("initial configuration writes");
    environment.set("TELCHAR_CONFIG", &config_path);
    let original = load(&environment).expect("initial configuration loads");

    fs::write(
        &config_path,
        format!(
            "route_trivial_local = false\n{}{}",
            backend("builder-a", 1),
            backend("builder-b", 2)
        ),
    )
    .expect("additive configuration writes");
    let additive = load(&environment).expect("additive configuration loads");
    assert_eq!(
        original
            .validate_static_ssh_reload(&additive)
            .expect("additive reload validates"),
        telchar::service::config::StaticSshReloadChanges {
            added: 1,
            removed: 0,
        }
    );

    fs::write(
        &config_path,
        format!("route_trivial_local = false\n{}", backend("builder-a", 2)),
    )
    .expect("changed configuration writes");
    let changed = load(&environment).expect("changed configuration loads");
    assert!(original.validate_static_ssh_reload(&changed).is_err());

    fs::write(&config_path, "route_trivial_local = false\n").expect("removed configuration writes");
    let removed = load(&environment).expect("removed configuration loads");
    assert_eq!(
        original
            .validate_static_ssh_reload(&removed)
            .expect("removal reload validates"),
        telchar::service::config::StaticSshReloadChanges {
            added: 0,
            removed: 1,
        }
    );

    fs::remove_dir_all(root).expect("fixture removes");
}

#[test]
fn static_ssh_backend_defaults_health_check_intervals() {
    let mut environment = Environment::default();
    let root = fixture_root("static-ssh-health-defaults");
    let identity_file = root.join("builder-key");
    let known_hosts_file = root.join("known-hosts");
    let ssh_program = root.join("ssh");
    fs::write(&identity_file, "private-key").expect("identity writes");
    fs::set_permissions(&identity_file, fs::Permissions::from_mode(0o600))
        .expect("identity permissions set");
    fs::write(&known_hosts_file, "builder.example ssh-ed25519 AAAA\n").expect("known hosts writes");
    fs::write(&ssh_program, "#!/bin/sh\nexit 1\n").expect("SSH program writes");
    fs::set_permissions(&ssh_program, fs::Permissions::from_mode(0o755))
        .expect("SSH program permissions set");
    let config_path = root.join("telchar.toml");
    fs::write(
        &config_path,
        format!(
            "route_trivial_local = false\n[[backends.ssh]]\nidentity_file = \"{}\"\nknown_hosts_file = \"{}\"\nssh_program = \"{}\"\n[backends.ssh.pool]\nsource = \"static\"\n[backends.ssh.pool.builder]\naddress = \"builder.example\"\n",
            identity_file.display(),
            known_hosts_file.display(),
            ssh_program.display()
        ),
    )
    .expect("configuration writes");
    environment.set("TELCHAR_CONFIG", &config_path);

    let config = load(&environment).expect("configuration loads");
    let backend = &config.static_ssh_backends()[0];
    assert_eq!(backend.ready_check_interval().as_secs(), 300);
    assert_eq!(backend.unavailable_check_interval().as_secs(), 60);
    assert_eq!(backend.check_timeout().as_secs(), 10);

    assert_eq!(
        config.static_ssh_backends()[0].input_source(),
        telchar::service::config::InputSource::Gateway
    );
    assert_eq!(
        config.static_ssh_backends()[0]
            .input_substitution_timeout()
            .as_secs(),
        60
    );
    fs::remove_dir_all(root).expect("fixture removes");
}

#[test]
fn static_ssh_backend_rejects_unpinned_or_unsafe_credentials() {
    let mut environment = Environment::default();
    let root = fixture_root("invalid-static-ssh");
    let identity_file = root.join("builder-key");
    fs::write(&identity_file, "private-key").expect("identity writes");
    fs::set_permissions(&identity_file, fs::Permissions::from_mode(0o644))
        .expect("identity permissions set");
    let config_path = root.join("telchar.toml");
    fs::write(
        &config_path,
        format!(
            r#"route_trivial_local = false

[[backends.ssh]]
identity_file = "{}"
known_hosts_file = "relative-known-hosts"

[backends.ssh.pool]
source = "static"

[backends.ssh.pool.builder]
address = "builder.example"
"#,
            identity_file.display()
        ),
    )
    .expect("configuration writes");
    environment.set("TELCHAR_CONFIG", &config_path);

    assert_eq!(
        load(&environment)
            .expect_err("unsafe SSH backend rejects")
            .kind(),
        std::io::ErrorKind::InvalidInput
    );

    fs::remove_dir_all(root).expect("fixture removes");
}

#[test]
fn static_ssh_backend_rejects_duplicate_names_and_missing_host_keys() {
    let mut environment = Environment::default();
    let root = fixture_root("ambiguous-static-ssh");
    let identity_file = root.join("builder-key");
    let known_hosts_file = root.join("known-hosts");
    fs::write(&identity_file, "private-key").expect("identity writes");
    fs::set_permissions(&identity_file, fs::Permissions::from_mode(0o600))
        .expect("identity permissions set");
    fs::write(&known_hosts_file, "\n# no pinned keys\n").expect("known hosts writes");
    let config_path = root.join("telchar.toml");
    let backend = format!(
        r#"route_trivial_local = false

[[backends.ssh]]
identity_file = "{}"
known_hosts_file = "{}"

[backends.ssh.pool]
source = "static"

[backends.ssh.pool.builder]
address = "builder.example"
"#,
        identity_file.display(),
        known_hosts_file.display()
    );
    fs::write(&config_path, format!("{backend}{backend}")).expect("configuration writes");
    environment.set("TELCHAR_CONFIG", &config_path);

    assert_eq!(
        load(&environment)
            .expect_err("ambiguous SSH backend rejects")
            .kind(),
        std::io::ErrorKind::InvalidInput
    );

    fs::write(&config_path, &backend).expect("configuration rewrites");
    assert_eq!(
        load(&environment)
            .expect_err("known-hosts file without a key rejects")
            .kind(),
        std::io::ErrorKind::InvalidInput
    );

    fs::write(&known_hosts_file, "builder.example ssh-ed25519 AAAA\n")
        .expect("known hosts rewrites");
    fs::set_permissions(&known_hosts_file, fs::Permissions::from_mode(0o666))
        .expect("known hosts permissions set");
    assert_eq!(
        load(&environment)
            .expect_err("writable known-hosts file rejects")
            .kind(),
        std::io::ErrorKind::InvalidInput
    );

    fs::remove_dir_all(root).expect("fixture removes");
}
