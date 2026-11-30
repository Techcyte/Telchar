use super::*;

#[test]
fn disconnected_graph_cancels_queued_node_without_waiting_for_subject_capacity() {
    let root = tempfile::tempdir().unwrap();
    let expression = format!(
        r#"derivation {{ name = "cancel-queued-graph"; system = builtins.currentSystem; builder = "/bin/sh"; args = [ "-c" "printf started > {}/started; printf done > $out" ]; }}"#,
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
    let config = root.path().join("config.toml");
    fs::write(&config, "route_trivial_local = false\nrunning_disconnect_policy = \"cancel-running\"\n[scheduling.default]\nmaximum_queued_builds = 16\nmaximum_active_builds = 1\n[backends.local]\nname = \"local\"\nsystem = \"x86_64-linux\"\nmaximum_concurrent_builds = 2\n").unwrap();
    let mut fixture = FrontendFixture::spawn_multi_with_store(
        "unix:///nix/var/nix/daemon-socket/socket",
        [("TELCHAR_CONFIG", config.display().to_string())],
    );
    let active = "/nix/store/00000000000000000000000000000000-saturated-graph.drv";
    telchar::persistence::claim_shared_build(
        fixture.database.url(),
        active,
        &[1; 32],
        "local",
        telchar::backend::BackendKind::Local,
        telchar::backend::BackendKind::Local.capabilities(),
        None,
        &["/nix/store/11111111111111111111111111111111-saturated-graph"],
    )
    .unwrap();
    telchar::persistence::enqueue_shared_build(
        fixture.database.url(),
        active,
        "ssh-pubkey:SHA256:fixture",
        16,
    )
    .unwrap();
    telchar::persistence::start_queued_shared_build(fixture.database.url(), active, 1).unwrap();
    let mut input = fixture.frontend.stdin.take().unwrap();
    let mut output = fixture.frontend.stdout.take().unwrap();
    complete_handshake(&mut input, &mut output);
    write_integer(&mut input, 46);
    write_integer(&mut input, 1);
    write_string(&mut input, format!("{target}!out").as_bytes());
    write_integer(&mut input, 0);
    input.flush().unwrap();
    wait_for_path_state_for(
        fixture.database.url(),
        &target,
        telchar::persistence::SharedBuildState::Claimed,
        Duration::from_secs(10),
    );
    fixture.frontend.kill().unwrap();
    fixture.frontend.wait().unwrap();
    drop(input);
    drop(output);
    wait_for_path_state_for(
        fixture.database.url(),
        &target,
        telchar::persistence::SharedBuildState::Failed,
        Duration::from_secs(10),
    );
    let active = telchar::persistence::read_shared_build(fixture.database.url(), active)
        .unwrap()
        .unwrap();
    assert_eq!(
        active.state,
        telchar::persistence::SharedBuildState::Running
    );
    assert!(!root.path().join("started").exists());
    let mut client = fixture.database.connect();
    // Shared-build failure commits before request attachment cleanup.
    let deadline = Instant::now() + Duration::from_secs(2);
    let attached = loop {
        let attached = client
            .query_one(
                "SELECT count(*) FROM request_attachments WHERE state = 'attached'",
                &[],
            )
            .unwrap()
            .get::<_, i64>(0);
        if attached == 0 {
            break attached;
        }
        assert!(
            Instant::now() < deadline,
            "requester disconnect left {attached} attachments attached"
        );
        thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(attached, 0);
    fixture.finish();
}
