use super::*;

#[test]
fn restart_recovers_running_node_without_dispatching_unstarted_graph_nodes() {
    let root = tempfile::tempdir().unwrap();
    let expression = format!(
        r#"let
        leaf = derivation {{ name = "graph-restart-leaf"; system = builtins.currentSystem; builder = "/bin/sh"; args = [ "-c" "printf started > {}/started; while [ ! -e {}/release ]; do :; done; printf leaf > $out" ]; }};
        in derivation {{ name = "graph-restart-root"; inherit leaf; system = builtins.currentSystem; builder = "/bin/sh"; args = [ "-c" "printf root > $out" ]; }}"#,
        root.path().display(),
        root.path().display()
    );
    let instantiated = Command::new("nix-instantiate")
        .args(["--store", "local", "--expr", &expression])
        .output()
        .unwrap();
    assert!(instantiated.status.success(), "{instantiated:?}");
    let target = String::from_utf8(instantiated.stdout)
        .unwrap()
        .trim()
        .to_owned();
    let dependencies = Command::new("nix-store")
        .args(["-qR", &target])
        .output()
        .unwrap();
    assert!(dependencies.status.success(), "{dependencies:?}");
    let leaf = String::from_utf8(dependencies.stdout)
        .unwrap()
        .lines()
        .find(|path| path.ends_with("-graph-restart-leaf.drv"))
        .unwrap()
        .to_owned();
    let config = root.path().join("config.toml");
    fs::write(&config, "route_trivial_local = false\n[backends.local]\nname = \"local\"\nsystem = \"x86_64-linux\"\nmaximum_concurrent_builds = 2\n").unwrap();
    let mut fixture = FrontendFixture::spawn_multi_with_store(
        "unix:///nix/var/nix/daemon-socket/socket",
        [("TELCHAR_CONFIG", config.display().to_string())],
    );
    let mut input = fixture.frontend.stdin.take().unwrap();
    let mut output = fixture.frontend.stdout.take().unwrap();
    complete_handshake(&mut input, &mut output);
    write_integer(&mut input, 46);
    write_integer(&mut input, 1);
    write_string(&mut input, format!("{target}!out").as_bytes());
    write_integer(&mut input, 0);
    input.flush().unwrap();
    wait_for_file_for(
        &root.path().join("started"),
        Duration::from_secs(10),
        "leaf did not enter gate",
    );
    wait_for_path_state_for(
        fixture.database.url(),
        &leaf,
        telchar::persistence::SharedBuildState::Running,
        Duration::from_secs(10),
    );
    assert!(
        telchar::persistence::read_shared_build(fixture.database.url(), &target)
            .unwrap()
            .is_none()
    );
    fixture.daemon.kill().unwrap();
    fixture.daemon.wait().unwrap();
    fixture.frontend.kill().unwrap();
    fixture.frontend.wait().unwrap();
    drop(input);
    drop(output);
    fs::write(root.path().join("release"), b"release").unwrap();
    fixture.database.expire_singleton_ownership("daemon");
    fixture.daemon = Command::new(env!("CARGO_BIN_EXE_telchar"))
        .args([
            "daemon",
            "--socket",
            fixture.root.join("daemon.sock").to_str().unwrap(),
            "--frontend-uid",
            &rustix::process::getuid().as_raw().to_string(),
        ])
        .env("TELCHAR_CONFIG", &config)
        .env("TELCHAR_DATABASE_URL", fixture.database.url())
        .env(
            "TELCHAR_GATEWAY_STORE_URI",
            "unix:///nix/var/nix/daemon-socket/socket",
        )
        .env(
            "TELCHAR_GATEWAY_GC_ROOT_DIRECTORY",
            fixture.root.join("gc-roots"),
        )
        .env("TELCHAR_GATEWAY_DISK_RESERVE_BYTES", "67108864")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(fs::File::create(fixture.root.join("daemon.stderr")).unwrap())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let build = telchar::persistence::read_shared_build(fixture.database.url(), &leaf)
            .unwrap()
            .unwrap();
        if matches!(
            build.state,
            telchar::persistence::SharedBuildState::Succeeded
                | telchar::persistence::SharedBuildState::Failed
        ) {
            break;
        }
        assert!(
            fixture.daemon.try_wait().unwrap().is_none(),
            "{}",
            fs::read_to_string(fixture.root.join("daemon.stderr")).unwrap()
        );
        assert!(Instant::now() < deadline, "running node was not recovered");
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        telchar::persistence::read_shared_build(fixture.database.url(), &target)
            .unwrap()
            .is_none()
    );
    let attempts = fixture
        .database
        .connect()
        .query_one(
            "SELECT count(*) FROM shared_build_attempts WHERE derivation_path = $1",
            &[&leaf],
        )
        .unwrap()
        .get::<_, i64>(0);
    assert_eq!(
        attempts, 1,
        "restart must not blindly retry local execution"
    );
    fixture.finish();
}
