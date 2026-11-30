use super::stored_dependencies::read_result_tail;
use super::*;

#[test]
fn running_graph_nodes_obey_failure_and_disconnect_policies() {
    for keep_going in [false, true] {
        for continuation in [false, true] {
            for cancel_running in [false, true] {
                running_failure_case(keep_going, continuation, cancel_running);
            }
        }
    }
}

fn running_failure_case(keep_going: bool, continuation: bool, cancel_running: bool) {
    let root = tempfile::tempdir().unwrap();
    let release_failure = root.path().join("release-failure");
    let release_sibling = root.path().join("release-sibling");
    let expression = format!(
        r#"let
        failed = derivation {{ name = "parallel-policy-failed"; system = builtins.currentSystem; builder = "/bin/sh"; args = [ "-c" "printf started > {}/failed; while [ ! -e {} ]; do :; done; exit 7" ]; }};
        sibling = derivation {{ name = "parallel-policy-sibling"; system = builtins.currentSystem; builder = "/bin/sh"; args = [ "-c" "printf started > {}/sibling; while [ ! -e {} ]; do :; done; printf done > $out" ]; }};
    in [ failed sibling ]"#,
        root.path().display(),
        release_failure.display(),
        root.path().display(),
        release_sibling.display()
    );
    let instantiated = Command::new("nix-instantiate")
        .args(["--store", "local", "--expr", &expression])
        .output()
        .unwrap();
    assert!(instantiated.status.success(), "{instantiated:?}");
    let targets = String::from_utf8(instantiated.stdout)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let config = root.path().join("config.toml");
    fs::write(&config, format!("route_trivial_local = false\ndirect_store_max_concurrent_nodes = 2\ndirect_store_keep_going = {keep_going}\ndirect_store_continue_after_failure = {continuation}\nrunning_disconnect_policy = \"{}\"\n[scheduling.default]\nmaximum_queued_builds = 16\nmaximum_active_builds = 2\n[backends.local]\nname = \"local\"\nsystem = \"x86_64-linux\"\nmaximum_concurrent_builds = 2\n", if cancel_running { "cancel-running" } else { "detach-and-finish" })).unwrap();
    let mut fixture = FrontendFixture::spawn_multi_with_store(
        "unix:///nix/var/nix/daemon-socket/socket",
        [("TELCHAR_CONFIG", config.display().to_string())],
    );
    let mut input = fixture.frontend.stdin.take().unwrap();
    let mut output = fixture.frontend.stdout.take().unwrap();
    complete_handshake(&mut input, &mut output);
    write_integer(&mut input, 46);
    write_integer(&mut input, 2);
    for target in &targets {
        write_string(&mut input, format!("{target}!out").as_bytes());
    }
    write_integer(&mut input, 0);
    input.flush().unwrap();
    wait_for_file_for(
        &root.path().join("failed"),
        Duration::from_secs(10),
        "failed node did not enter gate",
    );
    wait_for_file_for(
        &root.path().join("sibling"),
        Duration::from_secs(10),
        "sibling node did not enter gate",
    );
    let running = fixture
        .database
        .connect()
        .query_one(
            "SELECT count(*) FROM shared_builds WHERE state = 'running'",
            &[],
        )
        .unwrap()
        .get::<_, i64>(0);
    assert_eq!(running, 2);
    fs::write(&release_failure, b"release").unwrap();
    wait_for_path_state_for(
        fixture.database.url(),
        &targets[0],
        telchar::persistence::SharedBuildState::Failed,
        Duration::from_secs(10),
    );
    if !keep_going {
        loop {
            let frame = read_integer(&mut output);
            if frame == nix_worker_protocol::STDERR_NEXT {
                read_string(&mut output);
            } else {
                assert_eq!(frame, STDERR_LAST);
                break;
            }
        }
        assert_eq!(read_integer(&mut output), 1);
        assert_eq!(read_string(&mut output), format!("{}!out", targets[0]));
        assert_eq!(read_integer(&mut output), 3);
        assert!(!read_string(&mut output).is_empty());
        read_result_tail(&mut output, 0);
        assert_eq!(output.read(&mut [0]).unwrap(), 0);
        assert!(!release_sibling.exists());
    }
    if !keep_going && cancel_running {
        wait_for_path_state_for(
            fixture.database.url(),
            &targets[1],
            telchar::persistence::SharedBuildState::Failed,
            Duration::from_secs(10),
        );
    }
    fs::write(&release_sibling, b"release").unwrap();
    if keep_going || !cancel_running {
        wait_for_path_state_for(
            fixture.database.url(),
            &targets[1],
            telchar::persistence::SharedBuildState::Succeeded,
            Duration::from_secs(10),
        );
    }
    if keep_going {
        loop {
            let frame = read_integer(&mut output);
            if frame == nix_worker_protocol::STDERR_NEXT {
                read_string(&mut output);
            } else {
                assert_eq!(frame, STDERR_LAST);
                break;
            }
        }
        assert_eq!(read_integer(&mut output), 2);
        for (target, status) in targets.iter().zip([3, 0]) {
            assert_eq!(read_string(&mut output), format!("{target}!out"));
            assert_eq!(read_integer(&mut output), status);
            let message = read_string(&mut output);
            assert_eq!(message.is_empty(), status == 0);
            read_result_tail(&mut output, usize::from(status == 0));
        }
    }
    drop(input);
    drop(output);
    assert!(fixture.frontend.wait().unwrap().success());
    fixture.finish();
}
