//! Exercises cold stored dependency execution through admitted Telchar requests.

use super::*;

pub(super) fn read_result_tail(output: &mut impl Read, expected_outputs: usize) {
    for _ in 0..6 {
        assert_eq!(read_integer(output), 0);
    }
    assert_eq!(read_integer(output), expected_outputs as u64);
    for _ in 0..expected_outputs {
        let id = read_string(output);
        let value: serde_json::Value = serde_json::from_str(&read_string(output)).unwrap();
        assert_eq!(value["id"], id);
        let path = format!("/nix/store/{}", value["outPath"].as_str().unwrap());
        assert!(std::path::Path::new(&path).exists(), "{path}");
    }
}

#[test]
fn valid_local_outputs_without_shared_record_do_not_dispatch_backend() {
    let instantiated = Command::new("nix-instantiate")
        .args(["--store", "local", "--expr", r#"derivation { name = "telchar-local-without-record"; system = builtins.currentSystem; builder = "/bin/sh"; args = [ "-c" "printf retained > $out" ]; }"#])
        .output().unwrap();
    assert!(instantiated.status.success(), "{instantiated:?}");
    let drv = String::from_utf8(instantiated.stdout)
        .unwrap()
        .trim()
        .to_owned();
    let built = Command::new("nix-store")
        .args(["--realise", &drv, "--builders", ""])
        .output()
        .unwrap();
    assert!(built.status.success(), "{built:?}");
    let output_path = String::from_utf8(built.stdout).unwrap().trim().to_owned();
    let endpoint =
        telchar::store::GatewayStoreEndpoint::parse("unix:///nix/var/nix/daemon-socket/socket")
            .unwrap();
    let mut export = telchar::store::export::GatewayStoreExportBackend::new(endpoint);
    let target = telchar::backend::BackendTarget::new(
        "local",
        telchar::backend::BackendKind::Local,
        "x86_64-linux",
        [] as [&str; 0],
    )
    .unwrap();
    let request = telchar::build::BuildRequest::load_stored(
        std::path::Path::new(&drv),
        &mut export,
        &[target],
    )
    .unwrap();
    for (direct_store, policy) in [
        (false, "force_on"),
        (true, "force_on"),
        (false, "force_off"),
        (true, "passthru"),
    ] {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("policy.toml");
        fs::write(&config, format!("output_substitution = '{policy}'\nroute_trivial_local = false\n[backends.local]\nname = 'local'\nsystem = 'x86_64-linux'\nmaximum_concurrent_builds = 1\n")).unwrap();
        let mut fixture = FrontendFixture::spawn_configured_with_mode(
            None,
            Some("unix:///nix/var/nix/daemon-socket/socket"),
            [
                ("RUST_LOG", "info,telchar=debug".to_owned()),
                ("TELCHAR_CONFIG", config.display().to_string()),
                ("OTEL_SDK_DISABLED", "true".to_owned()),
            ],
            None,
            false,
        );
        assert!(
            telchar::persistence::read_shared_build(fixture.database.url(), &drv)
                .unwrap()
                .is_none()
        );
        let mut input = fixture.frontend.stdin.take().unwrap();
        let mut output = fixture.frontend.stdout.take().unwrap();
        complete_handshake(&mut input, &mut output);
        if direct_store {
            write_integer(&mut input, 9);
            write_integer(&mut input, 1);
            write_string(&mut input, format!("{drv}!out").as_bytes());
            write_integer(&mut input, 0);
            input.flush().unwrap();
            assert_eq!(read_integer(&mut output), STDERR_LAST);
            assert_eq!(read_integer(&mut output), 1);
        } else {
            super::build_failure::send_failure_build(&mut input, &request, "", false);
            if let Err(error) = read_build_status(&mut output, 2) {
                drop(input);
                drop(output);
                panic!("{error}: {}", fixture.finish());
            }
        }
        let build = telchar::persistence::read_shared_build(fixture.database.url(), &drv)
            .unwrap()
            .unwrap();
        assert_eq!(
            build.state,
            telchar::persistence::SharedBuildState::Succeeded
        );
        assert_eq!(build.build_request.as_ref(), Some(&request));
        assert_eq!(fs::read(&output_path).unwrap(), b"retained");
        let original: Option<Vec<u8>> = fixture
            .database
            .connect()
            .query_one(
                "SELECT original_derivation FROM shared_builds WHERE derivation_path=$1",
                &[&drv],
            )
            .unwrap()
            .get(0);
        assert_eq!(original, Some(fs::read(&drv).unwrap()));
        drop(input);
        drop(output);
        assert!(fixture.frontend.wait().unwrap().success());
        let diagnostic = fixture.finish();
        assert!(diagnostic.contains("reason=\"no-record\""), "{diagnostic}");
        assert!(
            diagnostic.contains("worker.build_derivation.substituted"),
            "{diagnostic}"
        );
        assert!(
            !diagnostic.contains("backend.execution.started"),
            "{diagnostic}"
        );
    }
}

#[test]
fn output_substitution_policy_controls_real_cache_fetch_before_backend_dispatch() {
    let root = tempfile::tempdir().unwrap();
    let cache = root.path().join("cache");
    let socket = root.path().join("cache-daemon.sock");
    let nix_config = format!(
        "{}\nsubstituters = file://{}\nrequire-sigs = false\n",
        std::env::var("NIX_CONFIG").unwrap(),
        cache.display()
    );
    let mut daemon = Command::new("nix-daemon")
        .env("NIX_DAEMON_SOCKET_PATH", &socket)
        .env("NIX_CONFIG", &nix_config)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !socket.exists() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }
    for (index, policy, allow, cached, fetch) in [
        (0, "force_on", false, true, true),
        (1, "passthru", true, true, true),
        (2, "passthru", false, true, false),
        (3, "force_off", true, true, false),
        (4, "force_on", true, false, false),
    ] {
        let expression = format!(
            r#"derivation {{ name = "telchar-policy-{index}"; system = builtins.currentSystem; builder = "/bin/sh"; allowSubstitutes = {allow}; args = [ "-c" "printf policy-{index} > $out" ]; }}"#
        );
        let result = Command::new("nix-instantiate")
            .args(["--store", "local", "--expr", &expression])
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        let drv = String::from_utf8(result.stdout).unwrap().trim().to_owned();
        let result = Command::new("nix-store")
            .args(["--realise", &drv, "--builders", ""])
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        let path = String::from_utf8(result.stdout).unwrap().trim().to_owned();
        if cached {
            let result = Command::new("nix")
                .args([
                    "--extra-experimental-features",
                    "nix-command",
                    "copy",
                    "--to",
                    &format!("file://{}", cache.display()),
                    &path,
                ])
                .output()
                .unwrap();
            assert!(result.status.success(), "{result:?}");
        }
        let result = Command::new("nix-store")
            .args(["--delete", &path])
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        let endpoint =
            telchar::store::GatewayStoreEndpoint::parse(&format!("unix://{}", socket.display()))
                .unwrap();
        let mut export = telchar::store::export::GatewayStoreExportBackend::new(endpoint);
        let target = telchar::backend::BackendTarget::new(
            "local",
            telchar::backend::BackendKind::Local,
            "x86_64-linux",
            [] as [&str; 0],
        )
        .unwrap();
        let request = telchar::build::BuildRequest::load_stored(
            std::path::Path::new(&drv),
            &mut export,
            &[target],
        )
        .unwrap();
        let config = root.path().join(format!("policy-{index}.toml"));
        fs::write(&config,format!("route_trivial_local = false\noutput_substitution = '{policy}'\n[backends.local]\nname = 'local'\nsystem = 'x86_64-linux'\nmaximum_concurrent_builds = 1\n")).unwrap();
        let mut fixture = FrontendFixture::spawn_multi_with_store(
            &format!("unix://{}", socket.display()),
            [
                ("TELCHAR_CONFIG", config.display().to_string()),
                ("RUST_LOG", "info,telchar=debug".to_owned()),
                ("OTEL_SDK_DISABLED", "true".to_owned()),
            ],
        );
        let mut input = fixture.frontend.stdin.take().unwrap();
        let mut output = fixture.frontend.stdout.take().unwrap();
        complete_handshake(&mut input, &mut output);
        super::build_failure::send_failure_build(&mut input, &request, "", false);
        if let Err(error) = read_build_status(&mut output, if fetch { 2 } else { 0 }) {
            drop(input);
            drop(output);
            panic!("{error}: {}", fixture.finish());
        }
        drop(input);
        drop(output);
        assert!(fixture.frontend.wait().unwrap().success());
        let diagnostic = fixture.finish();
        assert_eq!(
            diagnostic.contains("backend.execution.started"),
            !fetch,
            "policy={policy} allow={allow}: {diagnostic}"
        );
        assert!(diagnostic.contains("phase=\"substitute\""));
        if policy == "force_off" || (policy == "passthru" && !allow) {
            assert!(
                diagnostic.contains("all_local=false fetch=false"),
                "{diagnostic}"
            );
            assert!(
                !diagnostic.contains("worker.build_derivation.substituted"),
                "{diagnostic}"
            );
        }
        assert_eq!(
            fs::read(&path).unwrap(),
            format!("policy-{index}").as_bytes()
        );
    }
    daemon.kill().unwrap();
    daemon.wait().unwrap();
}

#[test]
fn direct_store_substitutes_dependency_before_admitting_build_only_ancestor() {
    assert!(
        std::env::var_os("TELCHAR_STORE_ROOT").is_some(),
        "run inside tests/canonical-store.sh"
    );
    let root = tempfile::tempdir().unwrap();
    let cache = root.path().join("dependency-cache");
    let socket = root.path().join("dependency-daemon.sock");
    let forbidden = root.path().join("ancestor-must-not-run");
    let ancestor = format!(
        r#"derivation {{ name = "cached-input-ancestor"; system = builtins.currentSystem; builder = "/bin/sh"; args = [ "-c" "test ! -e {} || exit 7; printf ancestor > $out" ]; }}"#,
        forbidden.display()
    );
    let dependency = format!(
        r#"derivation {{ name = "cached-input-dependency"; system = builtins.currentSystem; builder = "/bin/sh"; ancestor = {ancestor}; args = [ "-c" "read value < $ancestor; printf %s $value > $out" ]; }}"#
    );
    let instantiate = |expression: &str| {
        let result = Command::new("nix-instantiate")
            .args(["--store", "local", "--expr", expression])
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        String::from_utf8(result.stdout).unwrap().trim().to_owned()
    };
    let ancestor_drv = instantiate(&ancestor);
    let dependency_drv = instantiate(&dependency);
    let root_drv = instantiate(&format!(
        r#"derivation {{ name = "cached-input-root"; system = builtins.currentSystem; builder = "/bin/sh"; dependency = {dependency}; args = [ "-c" "read value < $dependency; printf %s $value > $out" ]; }}"#
    ));
    let built = Command::new("nix-store")
        .args(["--realise", &dependency_drv, "--builders", ""])
        .output()
        .unwrap();
    assert!(built.status.success(), "{built:?}");
    let dependency_path = String::from_utf8(built.stdout).unwrap().trim().to_owned();
    let copied = Command::new("nix")
        .args([
            "--extra-experimental-features",
            "nix-command",
            "copy",
            "--to",
            &format!("file://{}", cache.display()),
            &dependency_path,
        ])
        .output()
        .unwrap();
    assert!(copied.status.success(), "{copied:?}");
    let ancestor_output = Command::new("nix-store")
        .args(["--query", "--outputs", &ancestor_drv])
        .output()
        .unwrap();
    assert!(ancestor_output.status.success(), "{ancestor_output:?}");
    let ancestor_path = String::from_utf8(ancestor_output.stdout)
        .unwrap()
        .trim()
        .to_owned();
    let deleted = Command::new("nix-store")
        .args(["--delete", &dependency_path, &ancestor_path])
        .output()
        .unwrap();
    assert!(deleted.status.success(), "{deleted:?}");
    fs::write(&forbidden, "fail any ancestor execution").unwrap();
    let nix_config = format!(
        "{}\nsubstituters = file://{}\nrequire-sigs = false\n",
        std::env::var("NIX_CONFIG").unwrap(),
        cache.display()
    );
    let mut daemon = Command::new("nix-daemon")
        .env("NIX_DAEMON_SOCKET_PATH", &socket)
        .env("NIX_CONFIG", nix_config)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !socket.exists() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }
    let mut fixture = FrontendFixture::spawn_multi_with_store(
        &format!("unix://{}", socket.display()),
        [
            ("OTEL_SDK_DISABLED", "true".to_owned()),
            ("RUST_LOG", "info,telchar=debug".to_owned()),
        ],
    );
    let mut input = fixture.frontend.stdin.take().unwrap();
    let mut output = fixture.frontend.stdout.take().unwrap();
    complete_handshake(&mut input, &mut output);
    write_integer(&mut input, 9);
    write_integer(&mut input, 1);
    write_string(&mut input, format!("{root_drv}!out").as_bytes());
    write_integer(&mut input, 0);
    input.flush().unwrap();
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
    let build = telchar::persistence::read_shared_build(fixture.database.url(), &root_drv)
        .unwrap()
        .unwrap();
    assert_eq!(
        build.state,
        telchar::persistence::SharedBuildState::Succeeded
    );
    for drv in [&dependency_drv, &ancestor_drv] {
        assert!(
            telchar::persistence::read_shared_build(fixture.database.url(), drv)
                .unwrap()
                .is_none(),
            "cached input must not become an assigned execution"
        );
    }
    assert!(!std::path::Path::new(&ancestor_path).exists());
    assert_eq!(fs::read(&dependency_path).unwrap(), b"ancestor");
    drop(input);
    drop(output);
    assert!(fixture.frontend.wait().unwrap().success());
    let diagnostic = fixture.finish();
    let summary = diagnostic
        .lines()
        .find(|line| line.contains("gateway.stored_graph.substitution_completed"))
        .unwrap();
    assert!(
        summary.contains("attempted=1 hits=1 misses=0 errors=0"),
        "{summary}"
    );
    assert!(
        !diagnostic.contains("operation=\"ensure-path\""),
        "{diagnostic}"
    );
    daemon.kill().unwrap();
    daemon.wait().unwrap();
}

#[test]
fn direct_store_results_select_requested_outputs() {
    let expression = r#"derivation { name = "selected-store-outputs"; system = builtins.currentSystem; builder = "/bin/sh"; outputs = [ "out" "dev" ]; args = [ "-c" "printf out > $out; printf dev > $dev" ]; }"#;
    let instantiated = Command::new("nix-instantiate")
        .args(["--store", "local", "--expr", expression])
        .output()
        .unwrap();
    assert!(instantiated.status.success(), "{instantiated:?}");
    let drv = String::from_utf8(instantiated.stdout)
        .unwrap()
        .trim()
        .to_owned();
    let mut fixture = FrontendFixture::spawn_multi_with_store(
        "unix:///nix/var/nix/daemon-socket/socket",
        [] as [(&str, String); 0],
    );
    let mut input = fixture.frontend.stdin.take().unwrap();
    let mut output = fixture.frontend.stdout.take().unwrap();
    complete_handshake(&mut input, &mut output);
    for selections in [vec!["out"], vec!["out", "dev", "*", "out,dev"]] {
        write_integer(&mut input, 46);
        write_integer(&mut input, selections.len() as u64);
        for selection in &selections {
            write_string(&mut input, format!("{drv}!{selection}").as_bytes());
        }
        write_integer(&mut input, 0);
        input.flush().unwrap();
        loop {
            let frame = read_integer(&mut output);
            if frame == nix_worker_protocol::STDERR_NEXT {
                read_string(&mut output);
            } else {
                assert_eq!(frame, STDERR_LAST);
                break;
            }
        }
        assert_eq!(read_integer(&mut output), selections.len() as u64);
        for selection in selections {
            assert_eq!(read_string(&mut output), format!("{drv}!{selection}"));
            assert!(matches!(read_integer(&mut output), 0 | 2));
            assert!(read_string(&mut output).is_empty());
            for _ in 0..6 {
                assert_eq!(read_integer(&mut output), 0);
            }
            let count = read_integer(&mut output);
            let expected = if selection == "*" || selection == "out,dev" {
                vec!["dev", "out"]
            } else {
                vec![selection]
            };
            assert_eq!(count, expected.len() as u64);
            let mut names = Vec::new();
            for _ in 0..count {
                let id = read_string(&mut output);
                names.push(id.split('!').next_back().unwrap().to_owned());
                let value: serde_json::Value =
                    serde_json::from_str(&read_string(&mut output)).unwrap();
                assert_eq!(value["id"], id);
            }
            names.sort();
            assert_eq!(names, expected);
        }
    }
    drop(input);
    drop(output);
    assert!(fixture.frontend.wait().unwrap().success());
    fixture.finish();
}

#[test]
fn independent_stored_nodes_run_before_either_is_released() {
    stored_node_concurrency(2, 2);
}

#[test]
fn ready_stored_nodes_respect_session_cap() {
    stored_node_concurrency(3, 2);
}

fn stored_node_concurrency(leaves: usize, cap: usize) {
    let root = tempfile::tempdir().unwrap();
    let release = root.path().join("release");
    let expression = format!(
        r#"let
          make = name: derivation {{ inherit name; system = builtins.currentSystem; builder = "/bin/sh"; args = [ "-c" "printf started > {}/$name; while [ ! -e {} ]; do :; done; printf ready > $out" ]; }};
          leaves = builtins.genList (index: make "parallel-leaf-${{toString index}}") {leaves};
        in derivation {{ name = "parallel-root"; inherit leaves; system = builtins.currentSystem; builder = "/bin/sh"; args = [ "-c" "for leaf in $leaves; do read value < $leaf; done; printf complete > $out" ]; }}"#,
        root.path().display(),
        release.display()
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
    fs::write(&config, format!("route_trivial_local = false\ndirect_store_max_concurrent_nodes = {cap}\n[scheduling.default]\nmaximum_queued_builds = 16\nmaximum_active_builds = 4\n[backends.local]\nname = \"local\"\nsystem = \"x86_64-linux\"\nmaximum_concurrent_builds = 4\n")).unwrap();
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
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut observed_parallel = false;
    let mut exceeded_cap = false;
    while Instant::now() < deadline {
        let mut database = fixture.database.connect();
        let running = database.query_one(
            "SELECT count(*) FROM shared_builds WHERE state = 'running' AND derivation_path LIKE '%-parallel-leaf-%.drv'", &[]
        ).unwrap().get::<_, i64>(0);
        let started = fs::read_dir(root.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("parallel-leaf-")
            })
            .count();
        if running > cap as i64 || started > cap {
            exceeded_cap = true;
            break;
        }
        if running == cap as i64 && started == cap {
            assert_eq!(
                database
                    .query_one(
                        "SELECT count(*) FROM shared_builds WHERE derivation_path = $1",
                        &[&target]
                    )
                    .unwrap()
                    .get::<_, i64>(0),
                0
            );
            observed_parallel = true;
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    fs::write(&release, b"release").unwrap();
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
    assert_eq!(read_string(&mut output), format!("{target}!out"));
    let status = read_integer(&mut output);
    let message = read_string(&mut output);
    assert_eq!(status, 0, "{message}");
    assert!(message.is_empty());
    read_result_tail(&mut output, 1);
    drop(input);
    drop(output);
    assert!(fixture.frontend.wait().unwrap().success());
    fixture.finish();
    assert!(!exceeded_cap, "session node cap exceeded before release");
    assert!(
        observed_parallel,
        "independent graph nodes did not run concurrently before release"
    );
}

#[test]
fn several_stored_targets_share_one_execution() {
    let expression = r#"let
      leaf = derivation { name = "telchar-multiple-leaf"; system = builtins.currentSystem; builder = "/bin/sh"; args = [ "-c" "printf leaf > $out" ]; };
      make = name: derivation { inherit name leaf; system = builtins.currentSystem; builder = "/bin/sh"; args = [ "-c" "read value < $leaf; printf '%s-target' $value > $out" ]; };
    in [ (make "telchar-multiple-first") (make "telchar-multiple-second") ]"#;
    let instantiated = Command::new("nix-instantiate")
        .args(["--store", "local", "--expr", expression])
        .output()
        .unwrap();
    assert!(instantiated.status.success(), "{instantiated:?}");
    let targets = String::from_utf8(instantiated.stdout)
        .unwrap()
        .lines()
        .map(|path| format!("{path}!out"))
        .collect::<Vec<_>>();
    assert_eq!(targets.len(), 2);
    let mut fixture = FrontendFixture::spawn_multi_with_store(
        "unix:///nix/var/nix/daemon-socket/socket",
        [] as [(&str, String); 0],
    );
    let mut input = fixture.frontend.stdin.take().unwrap();
    let mut output = fixture.frontend.stdout.take().unwrap();
    complete_handshake(&mut input, &mut output);
    write_integer(&mut input, 46);
    let mut requested = targets.clone();
    requested[1] = requested[1].replace("!out", "!*");
    requested.push(targets[0].clone());
    write_integer(&mut input, requested.len() as u64);
    for target in &requested {
        write_string(&mut input, target.as_bytes());
    }
    write_integer(&mut input, 0);
    input.flush().unwrap();
    let frame = loop {
        let frame = read_integer(&mut output);
        if frame != nix_worker_protocol::STDERR_NEXT {
            break frame;
        }
        read_string(&mut output);
    };
    assert_eq!(
        frame, STDERR_LAST,
        "multi-target request must complete normally"
    );
    assert_eq!(read_integer(&mut output), 3);
    for target in &requested {
        assert_eq!(read_string(&mut output), *target);
        assert_eq!(read_integer(&mut output), 0);
        assert_eq!(read_string(&mut output), "");
        read_result_tail(&mut output, 1);
    }
    let first_drv = targets[0].split('!').next().unwrap();
    let output_path = Command::new("nix-store")
        .args(["-q", "--outputs", first_drv])
        .output()
        .unwrap();
    assert!(output_path.status.success(), "{output_path:?}");
    let output_path = String::from_utf8(output_path.stdout)
        .unwrap()
        .trim()
        .to_owned();
    // Telchar treats plain .drv as a build request; stock Nix treats it as an opaque path.
    for operation in [46, 9] {
        write_integer(&mut input, operation);
        write_integer(&mut input, 2);
        write_string(&mut input, output_path.as_bytes());
        write_string(&mut input, first_drv.as_bytes());
        write_integer(&mut input, 0);
        input.flush().unwrap();
        assert_eq!(read_integer(&mut output), STDERR_LAST);
        assert_eq!(
            read_integer(&mut output),
            if operation == 46 { 2 } else { 1 }
        );
        if operation == 46 {
            for target in [&output_path, first_drv] {
                assert_eq!(read_string(&mut output), target);
                assert_eq!(read_integer(&mut output), 2);
                assert_eq!(read_string(&mut output), "");
                read_result_tail(&mut output, usize::from(target.ends_with(".drv")));
            }
        }
    }
    drop(input);
    drop(output);
    assert!(fixture.frontend.wait().unwrap().success());
    let mut database = fixture.database.connect();
    assert_eq!(
        database
            .query_one("SELECT count(*) FROM shared_build_attempts", &[])
            .unwrap()
            .get::<_, i64>(0),
        3
    );
    assert_eq!(database.query_one("SELECT count(*) FROM shared_build_attempts WHERE derivation_path LIKE '%-telchar-multiple-leaf.drv'", &[]).unwrap().get::<_, i64>(0), 1);
    fixture.finish();
}

#[test]
fn multiple_target_failures_obey_connection_keep_going() {
    for (
        operation,
        options,
        dependency_failure,
        default_keep_going,
        continuation,
        cancel_running,
    ) in [
        (46, Some(false), false, false, true, false),
        (46, Some(true), false, false, true, false),
        (9, Some(false), false, false, true, false),
        (9, Some(true), false, false, true, false),
        (46, Some(false), true, false, true, false),
        (46, Some(true), true, false, true, false),
        (46, None, false, false, true, false),
        (9, None, false, false, true, false),
        (46, None, false, false, false, false),
        (46, None, false, false, true, true),
        (46, None, false, true, false, false),
        (46, Some(false), false, true, false, false),
        (46, Some(true), false, false, false, false),
    ] {
        let keep_going = options.unwrap_or(default_keep_going);
        let continues = keep_going || (continuation && !cancel_running);
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config.toml");
        fs::write(&config, format!("route_trivial_local = false\ndirect_store_max_concurrent_nodes = 1\ndirect_store_keep_going = {default_keep_going}\ndirect_store_continue_after_failure = {continuation}\nrunning_disconnect_policy = \"{}\"\n[backends.local]\nname = \"local\"\nsystem = \"x86_64-linux\"\nmaximum_concurrent_builds = 1\n", if cancel_running { "cancel-running" } else { "detach-and-finish" })).unwrap();
        let name = format!(
            "{operation}-{}-{dependency_failure}-{default_keep_going}-{continuation}-{cancel_running}",
            options
                .map(|value| value.to_string())
                .unwrap_or_else(|| "default".to_owned())
        );
        let expression = format!(
            r#"let
          failed = derivation {{ name = "multiple-failed-{name}"; system = builtins.currentSystem; builder = "/bin/sh"; args = [ "-c" "exit 7" ]; }};
          dependent = derivation {{ name = "multiple-dependent-{name}"; inherit failed; system = builtins.currentSystem; builder = "/bin/sh"; args = [ "-c" "printf dependent > $out" ]; }};
          unrelated = derivation {{ name = "multiple-unrelated-{name}"; system = builtins.currentSystem; builder = "/bin/sh"; args = [ "-c" "printf unrelated > $out" ]; }};
        in [ failed dependent unrelated ]"#
        );
        let expression = if dependency_failure {
            expression.replace(
                "in [ failed dependent unrelated ]",
                "in [ dependent unrelated ]",
            )
        } else {
            expression
        };
        let instantiated = Command::new("nix-instantiate")
            .args(["--store", "local", "--expr", &expression])
            .output()
            .unwrap();
        assert!(instantiated.status.success(), "{instantiated:?}");
        let targets = String::from_utf8(instantiated.stdout)
            .unwrap()
            .lines()
            .map(|path| format!("{path}!out"))
            .collect::<Vec<_>>();
        let mut fixture = FrontendFixture::spawn_multi_with_store(
            "unix:///nix/var/nix/daemon-socket/socket",
            [("TELCHAR_CONFIG", config.display().to_string())],
        );
        let mut input = fixture.frontend.stdin.take().unwrap();
        let mut output = fixture.frontend.stdout.take().unwrap();
        complete_handshake(&mut input, &mut output);
        if let Some(keep_going) = options {
            write_integer(&mut input, 19);
            for value in [0, u64::from(keep_going), 0, 0, 1, 0, 1, 7, 0, 0, 1, 0, 0] {
                write_integer(&mut input, value);
            }
            input.flush().unwrap();
            assert_eq!(read_integer(&mut output), STDERR_LAST);
        }
        write_integer(&mut input, operation);
        write_integer(&mut input, targets.len() as u64);
        for target in &targets {
            write_string(&mut input, target.as_bytes());
        }
        write_integer(&mut input, 0);
        input.flush().unwrap();
        loop {
            let frame = read_integer(&mut output);
            if frame == nix_worker_protocol::STDERR_NEXT {
                read_string(&mut output);
            } else {
                assert_eq!(
                    frame,
                    if operation == 46 {
                        STDERR_LAST
                    } else {
                        STDERR_ERROR
                    }
                );
                break;
            }
        }
        if operation == 9 {
            assert_eq!(read_string(&mut output), "Error");
            assert_eq!(read_integer(&mut output), 0);
            assert_eq!(read_string(&mut output), "Error");
            let message = read_string(&mut output);
            let paths = targets
                .iter()
                .take(if keep_going { 2 } else { 3 })
                .map(|target| target.split('!').next().unwrap())
                .collect::<std::collections::BTreeSet<_>>();
            assert_eq!(
                message,
                format!(
                    "build of \u{1b}[35;1m{}\u{1b}[0m failed",
                    paths
                        .iter()
                        .map(|path| format!("'{path}'"))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            );
            assert_eq!(read_integer(&mut output), 0);
            assert_eq!(read_integer(&mut output), 0);
        } else {
            // A one-node session cap keeps the independent goal pending at first failure.
            let statuses = if dependency_failure {
                if keep_going { vec![10, 0] } else { vec![10] }
            } else if keep_going {
                vec![3, 10, 0]
            } else {
                vec![3, 10]
            };
            assert_eq!(read_integer(&mut output), statuses.len() as u64);
            for (target, status) in targets.iter().zip(statuses) {
                assert_eq!(read_string(&mut output), *target);
                assert_eq!(read_integer(&mut output), status);
                let message = read_string(&mut output);
                if status == 10 {
                    assert!(message.contains("1 dependency failed"), "{message}");
                }
                assert_eq!(message.is_empty(), status == 0);
                read_result_tail(&mut output, usize::from(status < 3));
            }
        }
        if keep_going {
            write_integer(&mut input, 31);
            write_integer(&mut input, 0);
            write_integer(&mut input, 0);
            input.flush().unwrap();
            assert_eq!(read_integer(&mut output), STDERR_LAST);
            assert_eq!(read_integer(&mut output), 0);
        } else {
            assert_eq!(output.read(&mut [0]).unwrap(), 0);
        }
        let unrelated = targets.last().unwrap().split('!').next().unwrap();
        if continues {
            wait_for_path_state_for(
                fixture.database.url(),
                unrelated,
                telchar::persistence::SharedBuildState::Succeeded,
                Duration::from_secs(10),
            );
        } else {
            assert!(
                telchar::persistence::read_shared_build(fixture.database.url(), unrelated)
                    .unwrap()
                    .is_none()
            );
        }
        drop(input);
        drop(output);
        assert!(fixture.frontend.wait().unwrap().success());
        let count = fixture
            .database
            .connect()
            .query_one("SELECT count(*) FROM shared_build_attempts", &[])
            .unwrap()
            .get::<_, i64>(0);
        assert_eq!(count, if continues { 2 } else { 1 });
        fixture.finish();
    }
}

#[test]
fn detached_multiple_targets_finish_and_retain_opaque_target() {
    let root = tempfile::tempdir().unwrap();
    let started = root.path().join("started");
    let release = root.path().join("release");
    let follower_release = root.path().join("follower-release");
    fs::write(root.path().join("opaque"), b"opaque").unwrap();
    let opaque = Command::new("nix-store")
        .args(["--add", root.path().join("opaque").to_str().unwrap()])
        .output()
        .unwrap();
    assert!(opaque.status.success(), "{opaque:?}");
    let opaque = String::from_utf8(opaque.stdout).unwrap().trim().to_owned();
    let expression = format!(
        r#"let
      leaf = derivation {{ name = "multiple-detached-leaf"; system = builtins.currentSystem; builder = "/bin/sh"; args = [ "-c" "printf started > {}; while [ ! -e {} ]; do :; done; printf leaf > $out" ]; }};
      make = name: derivation {{ inherit name leaf; system = builtins.currentSystem; builder = "/bin/sh"; args = [ "-c" "printf done > $out" ]; }};
      shared = derivation {{ name = "multiple-detached-shared"; system = builtins.currentSystem; builder = "/bin/sh"; args = [ "-c" "while [ ! -e {} ]; do :; done; printf shared > $out" ]; }};
    in [ (make "multiple-detached-first") shared (make "multiple-detached-second") ]"#,
        started.display(),
        release.display(),
        follower_release.display()
    );
    let instantiated = Command::new("nix-instantiate")
        .args(["--store", "local", "--expr", &expression])
        .output()
        .unwrap();
    assert!(instantiated.status.success(), "{instantiated:?}");
    let targets = String::from_utf8(instantiated.stdout).unwrap();
    let config = root.path().join("config.toml");
    fs::write(&config, "route_trivial_local = false\n[backends.local]\nname = \"local\"\nsystem = \"x86_64-linux\"\nmaximum_concurrent_builds = 2\n").unwrap();
    let mut fixture = FrontendFixture::spawn_multi_with_store(
        "unix:///nix/var/nix/daemon-socket/socket",
        [("TELCHAR_CONFIG", config.display().to_string())],
    );
    let mut leader = fixture.spawn_frontend();
    let mut leader_input = leader.stdin.take().unwrap();
    let mut leader_output = leader.stdout.take().unwrap();
    complete_handshake(&mut leader_input, &mut leader_output);
    let shared = targets.lines().nth(1).unwrap();
    write_integer(&mut leader_input, 46);
    write_integer(&mut leader_input, 1);
    write_string(&mut leader_input, format!("{shared}!out").as_bytes());
    write_integer(&mut leader_input, 0);
    leader_input.flush().unwrap();
    wait_for_path_state_for(
        fixture.database.url(),
        shared,
        telchar::persistence::SharedBuildState::Running,
        Duration::from_secs(10),
    );
    let mut input = fixture.frontend.stdin.take().unwrap();
    let mut output = fixture.frontend.stdout.take().unwrap();
    complete_handshake(&mut input, &mut output);
    write_integer(&mut input, 46);
    write_integer(&mut input, 4);
    write_string(&mut input, opaque.as_bytes());
    for target in targets.lines() {
        write_string(&mut input, format!("{target}!out").as_bytes());
    }
    write_integer(&mut input, 0);
    input.flush().unwrap();
    wait_for_file_for(&started, Duration::from_secs(10), "leaf did not start");
    let deleted = Command::new("nix-store")
        .args(["--delete", &opaque])
        .output()
        .unwrap();
    assert!(
        !deleted.status.success(),
        "opaque request target must be rooted: {deleted:?}"
    );
    assert!(
        String::from_utf8_lossy(&deleted.stderr).contains("is still alive"),
        "{deleted:?}"
    );
    fixture.frontend.kill().unwrap();
    fixture.frontend.wait().unwrap();
    drop(input);
    drop(output);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let stderr = fs::read_to_string(fixture.root.join("daemon.stderr")).unwrap();
        if stderr.contains("worker.build_derivation.requester_detached") {
            break;
        }
        assert!(Instant::now() < deadline, "{stderr}");
        thread::sleep(Duration::from_millis(10));
    }
    fs::write(&release, b"release").unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let count = fixture.database.connect().query_one("SELECT count(*) FROM request_attachments JOIN build_requests USING (request_id) WHERE derivation_path = $1", &[&shared]).unwrap().get::<_, i64>(0);
        if count >= 2 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "detached request did not join shared build"
        );
        thread::sleep(Duration::from_millis(10));
    }
    fs::write(&follower_release, b"release").unwrap();
    for target in targets.lines() {
        wait_for_path_state_for(
            fixture.database.url(),
            target,
            telchar::persistence::SharedBuildState::Succeeded,
            Duration::from_secs(20),
        );
    }
    loop {
        let frame = read_integer(&mut leader_output);
        if frame == nix_worker_protocol::STDERR_NEXT {
            read_string(&mut leader_output);
        } else {
            assert_eq!(frame, STDERR_LAST);
            break;
        }
    }
    assert_eq!(read_integer(&mut leader_output), 1);
    assert_eq!(read_string(&mut leader_output), format!("{shared}!out"));
    assert_eq!(read_integer(&mut leader_output), 0);
    assert_eq!(read_string(&mut leader_output), "");
    read_result_tail(&mut leader_output, 1);
    drop(leader_input);
    drop(leader_output);
    assert!(leader.wait().unwrap().success());
    fixture.finish();
}

#[test]
fn failed_direct_store_request_answers_before_background_completion() {
    let root = tempfile::tempdir().unwrap();
    let release = root.path().join("release");
    let started = root.path().join("started");
    let expression = format!(
        r#"let
      failed = derivation {{ name = "fail-fast-failed"; system = builtins.currentSystem; builder = "/bin/sh"; args = [ "-c" "exit 7" ]; }};
      unrelated = derivation {{ name = "fail-fast-unrelated"; system = builtins.currentSystem; builder = "/bin/sh"; args = [ "-c" "printf started > {}; while [ ! -e {} ]; do :; done; printf unrelated > $out" ]; }};
    in [ failed unrelated ]"#,
        started.display(),
        release.display()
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
    fs::write(&config, "route_trivial_local = false\n[scheduling.default]\nmaximum_queued_builds = 16\nmaximum_active_builds = 2\n[backends.local]\nname = \"local\"\nsystem = \"x86_64-linux\"\nmaximum_concurrent_builds = 2\n").unwrap();
    let mut fixture = FrontendFixture::spawn_multi_with_store(
        "unix:///nix/var/nix/daemon-socket/socket",
        [("TELCHAR_CONFIG", config.display().to_string())],
    );
    let mut input = fixture.frontend.stdin.take().unwrap();
    let mut output = fixture.frontend.stdout.take().unwrap();
    complete_handshake(&mut input, &mut output);
    let send = |input: &mut std::process::ChildStdin, targets: &[String]| {
        write_integer(input, 46);
        write_integer(input, targets.len() as u64);
        for target in targets {
            write_string(input, format!("{target}!out").as_bytes());
        }
        write_integer(input, 0);
        input.flush().unwrap();
    };
    send(&mut input, &targets);
    let response = thread::spawn(move || {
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
        assert!(read_string(&mut output).ends_with("-fail-fast-failed.drv!out"));
        assert_eq!(read_integer(&mut output), 3);
        assert!(!read_string(&mut output).is_empty());
        for _ in 0..7 {
            assert_eq!(read_integer(&mut output), 0);
        }
        assert_eq!(output.read(&mut [0]).unwrap(), 0);
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    while !response.is_finished() {
        if Instant::now() >= deadline {
            fs::write(&release, b"release").unwrap();
            response.join().unwrap();
            panic!("failure response waited for unrelated target");
        }
        thread::sleep(Duration::from_millis(10));
    }
    response.join().unwrap();
    assert!(!release.exists());
    wait_for_file_for(
        &started,
        Duration::from_secs(10),
        "background target did not start",
    );
    let mut follower = fixture.spawn_frontend();
    let mut follower_input = follower.stdin.take().unwrap();
    let mut follower_output = follower.stdout.take().unwrap();
    complete_handshake(&mut follower_input, &mut follower_output);
    write_integer(&mut follower_input, 19);
    for value in [0, 1, 0, 0, 1, 0, 1, 7, 0, 0, 1, 0, 0] {
        write_integer(&mut follower_input, value);
    }
    follower_input.flush().unwrap();
    assert_eq!(read_integer(&mut follower_output), STDERR_LAST);
    send(&mut follower_input, &targets);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let count = fixture.database.connect().query_one("SELECT count(*) FROM request_attachments JOIN build_requests USING (request_id) WHERE derivation_path = $1", &[&targets[1]]).unwrap().get::<_, i64>(0);
        if count >= 2 {
            break;
        }
        assert!(Instant::now() < deadline, "resubmission did not attach");
        thread::sleep(Duration::from_millis(10));
    }
    fs::write(&release, b"release").unwrap();
    loop {
        let frame = read_integer(&mut follower_output);
        if frame == nix_worker_protocol::STDERR_NEXT {
            read_string(&mut follower_output);
        } else {
            assert_eq!(frame, STDERR_LAST);
            break;
        }
    }
    assert_eq!(read_integer(&mut follower_output), 2);
    assert_eq!(
        read_string(&mut follower_output),
        format!("{}!out", targets[0])
    );
    assert_eq!(read_integer(&mut follower_output), 3);
    assert!(!read_string(&mut follower_output).is_empty());
    for _ in 0..7 {
        assert_eq!(read_integer(&mut follower_output), 0);
    }
    assert_eq!(
        read_string(&mut follower_output),
        format!("{}!out", targets[1])
    );
    assert_eq!(read_integer(&mut follower_output), 0);
    assert!(read_string(&mut follower_output).is_empty());
    read_result_tail(&mut follower_output, 1);
    wait_for_path_state_for(
        fixture.database.url(),
        &targets[1],
        telchar::persistence::SharedBuildState::Succeeded,
        Duration::from_secs(10),
    );
    let outputs = Command::new("nix-store")
        .args(["-q", "--outputs", &targets[1]])
        .output()
        .unwrap();
    assert!(outputs.status.success(), "{outputs:?}");
    assert_eq!(
        fs::read(String::from_utf8(outputs.stdout).unwrap().trim()).unwrap(),
        b"unrelated"
    );
    drop(input);
    assert!(fixture.frontend.wait().unwrap().success());
    drop(follower_input);
    drop(follower_output);
    assert!(follower.wait().unwrap().success());
    fixture.finish();
}

#[test]
fn disconnected_failed_graph_obeys_continuation_policy() {
    for continuation in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let started = root.path().join("started");
        let release = root.path().join("release");
        let expression = format!(
            r#"let
          failed = derivation {{ name = "disconnected-failure-{continuation}"; system = builtins.currentSystem; builder = "/bin/sh"; args = [ "-c" "printf started > {}; while [ ! -e {} ]; do :; done; exit 7" ]; }};
          dependent = derivation {{ name = "disconnected-dependent-{continuation}"; inherit failed; system = builtins.currentSystem; builder = "/bin/sh"; args = [ "-c" "printf dependent > $out" ]; }};
          unrelated = derivation {{ name = "disconnected-unrelated-{continuation}"; system = builtins.currentSystem; builder = "/bin/sh"; args = [ "-c" "printf unrelated > $out" ]; }};
        in [ failed unrelated dependent ]"#,
            started.display(),
            release.display()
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
        fs::write(&config, format!("route_trivial_local = false\ndirect_store_max_concurrent_nodes = 1\ndirect_store_continue_after_failure = {continuation}\n[backends.local]\nname = \"local\"\nsystem = \"x86_64-linux\"\nmaximum_concurrent_builds = 1\n")).unwrap();
        let mut fixture = FrontendFixture::spawn_multi_with_store(
            "unix:///nix/var/nix/daemon-socket/socket",
            [("TELCHAR_CONFIG", config.display().to_string())],
        );
        let mut input = fixture.frontend.stdin.take().unwrap();
        let mut output = fixture.frontend.stdout.take().unwrap();
        complete_handshake(&mut input, &mut output);
        write_integer(&mut input, 46);
        write_integer(&mut input, targets.len() as u64);
        for target in &targets {
            write_string(&mut input, format!("{target}!out").as_bytes());
        }
        write_integer(&mut input, 0);
        input.flush().unwrap();
        wait_for_file_for(
            &started,
            Duration::from_secs(10),
            "failed build did not start",
        );
        fixture.frontend.kill().unwrap();
        fixture.frontend.wait().unwrap();
        drop(input);
        drop(output);
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let log = fs::read_to_string(fixture.root.join("daemon.stderr")).unwrap();
            if log.contains("worker.build_derivation.requester_detached") {
                break;
            }
            assert!(Instant::now() < deadline, "{log}");
            thread::sleep(Duration::from_millis(10));
        }
        fs::write(&release, b"release").unwrap();
        wait_for_path_state_for(
            fixture.database.url(),
            &targets[0],
            telchar::persistence::SharedBuildState::Failed,
            Duration::from_secs(10),
        );
        if continuation {
            wait_for_path_state_for(
                fixture.database.url(),
                &targets[1],
                telchar::persistence::SharedBuildState::Succeeded,
                Duration::from_secs(10),
            );
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let open: i64 = fixture
                .database
                .connect()
                .query_one(
                    "SELECT count(*) FROM protocol_sessions WHERE state = 'open'",
                    &[],
                )
                .unwrap()
                .get(0);
            if open == 0 {
                break;
            }
            assert!(Instant::now() < deadline, "detached session did not close");
            thread::sleep(Duration::from_millis(10));
        }
        if !continuation {
            assert!(
                telchar::persistence::read_shared_build(fixture.database.url(), &targets[1])
                    .unwrap()
                    .is_none()
            );
        }
        fixture.finish();
    }
}

#[test]
fn combined_graph_limit_rejects_before_admission() {
    let expression = r#"let make = name: derivation { inherit name; system = builtins.currentSystem; builder = "/bin/sh"; args = [ "-c" "printf done > $out" ]; }; in [ (make "request-limit-first") (make "request-limit-second") ]"#;
    let instantiated = Command::new("nix-instantiate")
        .args(["--store", "local", "--expr", expression])
        .output()
        .unwrap();
    assert!(instantiated.status.success(), "{instantiated:?}");
    let targets = String::from_utf8(instantiated.stdout).unwrap();
    let config = tempfile::NamedTempFile::new().unwrap();
    fs::write(config.path(), "route_trivial_local = false\nmaximum_stored_build_nodes = 1\n[backends.local]\nname = \"local\"\nsystem = \"x86_64-linux\"\nmaximum_concurrent_builds = 1\n").unwrap();
    let mut fixture = FrontendFixture::spawn_multi_with_store(
        "unix:///nix/var/nix/daemon-socket/socket",
        [("TELCHAR_CONFIG", config.path().display().to_string())],
    );
    let mut input = fixture.frontend.stdin.take().unwrap();
    let mut output = fixture.frontend.stdout.take().unwrap();
    complete_handshake(&mut input, &mut output);
    write_integer(&mut input, 46);
    write_integer(&mut input, 2);
    for target in targets.lines() {
        write_string(&mut input, format!("{target}!out").as_bytes());
    }
    write_integer(&mut input, 0);
    input.flush().unwrap();
    assert_eq!(read_integer(&mut output), STDERR_ERROR);
    assert_eq!(read_string(&mut output), "Error");
    assert_eq!(read_integer(&mut output), 0);
    assert_eq!(read_string(&mut output), "Error");
    assert_eq!(
        read_string(&mut output),
        "invalid BuildPathsWithResults request"
    );
    assert_eq!(read_integer(&mut output), 0);
    assert_eq!(read_integer(&mut output), 0);
    drop(input);
    drop(output);
    assert!(fixture.frontend.wait().unwrap().success());
    assert_eq!(
        fixture
            .database
            .connect()
            .query_one("SELECT count(*) FROM build_requests", &[])
            .unwrap()
            .get::<_, i64>(0),
        0
    );
    let stderr = fixture.finish();
    assert!(stderr.contains("dependency-node-limit"), "{stderr}");
}

#[test]
fn cold_stored_dependencies_use_telchar_execution() {
    stored_dependency_build(false, false);
}

#[test]
fn build_paths_executes_cold_stored_dependencies() {
    stored_dependency_request(false, false, 9);
}

#[test]
fn build_paths_dependency_failure_preserves_session() {
    stored_dependency_request(true, false, 9);
}

#[test]
fn failed_stored_dependency_stops_root_and_preserves_session() {
    stored_dependency_build(true, false);
}

#[test]
fn prerequisite_survives_output_expiry_and_gc_before_consumer_admission() {
    stored_dependency_build(false, true);
}

#[test]
fn worker_and_stored_requests_share_transitive_input_identity() {
    for worker_first in [true, false] {
        let name = if worker_first {
            "worker-first"
        } else {
            "stored-first"
        };
        let expr = format!(
            r#"let leaf = builtins.toFile "identity-leaf-{name}" "leaf"; input = builtins.toFile "identity-input-{name}" leaf; in derivation {{ name = "identity-root-{name}"; system = builtins.currentSystem; builder = "/bin/sh"; inherit input; args = [ "-c" "printf done > $out" ]; }}"#
        );
        let instantiated = Command::new("nix-instantiate")
            .args(["--store", "local", "--expr", &expr])
            .output()
            .unwrap();
        assert!(instantiated.status.success(), "{instantiated:?}");
        let drv = String::from_utf8(instantiated.stdout)
            .unwrap()
            .trim()
            .to_owned();
        let endpoint =
            telchar::store::GatewayStoreEndpoint::parse("unix:///nix/var/nix/daemon-socket/socket")
                .unwrap();
        let mut export = telchar::store::export::GatewayStoreExportBackend::new(endpoint);
        let target = telchar::backend::BackendTarget::new(
            "local",
            telchar::backend::BackendKind::Local,
            "x86_64-linux",
            [] as [&str; 0],
        )
        .unwrap();
        let request = telchar::build::BuildRequest::load_stored(
            std::path::Path::new(&drv),
            &mut export,
            &[target],
        )
        .unwrap();
        let closure = Command::new("nix-store")
            .arg("-qR")
            .args(
                request
                    .input_sources()
                    .iter()
                    .map(|p| std::str::from_utf8(p).unwrap()),
            )
            .output()
            .unwrap();
        assert!(closure.status.success(), "{closure:?}");
        let inputs = String::from_utf8(closure.stdout)
            .unwrap()
            .lines()
            .map(|p| p.as_bytes().to_vec())
            .collect::<Vec<_>>();
        assert!(
            inputs.len() > request.input_sources().len(),
            "fixture must contain transitive references"
        );
        let mut worker = serde_json::to_value(&request).unwrap();
        worker["input_sources"] = serde_json::to_value(inputs).unwrap();
        let worker: telchar::build::BuildRequest = serde_json::from_value(worker).unwrap();
        let mut fixture = FrontendFixture::spawn_multi_with_store(
            "unix:///nix/var/nix/daemon-socket/socket",
            [("RUST_LOG", "info,telchar=debug".to_owned())],
        );
        let mut input = fixture.frontend.stdin.take().unwrap();
        let mut output = fixture.frontend.stdout.take().unwrap();
        complete_handshake(&mut input, &mut output);
        for keyed in [!worker_first, worker_first] {
            if keyed {
                write_integer(&mut input, 9);
                write_integer(&mut input, 1);
                write_string(&mut input, format!("{drv}!out").as_bytes());
                write_integer(&mut input, 0);
                input.flush().unwrap();
                assert_eq!(read_integer(&mut output), STDERR_LAST);
                assert_eq!(read_integer(&mut output), 1);
            } else {
                super::build_failure::send_failure_build(&mut input, &worker, "", false);
                read_build_status(&mut output, if worker_first { 0 } else { 2 }).unwrap();
            }
        }
        drop(input);
        drop(output);
        assert!(fixture.frontend.wait().unwrap().success());
        let diagnostic = fs::read_to_string(fixture.root.join("daemon.stderr")).unwrap();
        for marker in [
            "worker.build.cache_decision",
            "decision=\"hit\"",
            "decision=\"miss\"",
            "worker.response.boundary",
            "worker.build.execution_outcome",
        ] {
            assert!(diagnostic.contains(marker), "{marker}: {diagnostic}");
        }
        let mut restart = Command::new(env!("CARGO_BIN_EXE_telchar"));
        restart
            .args([
                "daemon",
                "--socket",
                fixture.root.join("daemon.sock").to_str().unwrap(),
                "--frontend-uid",
                &rustix::process::getuid().as_raw().to_string(),
            ])
            .env("TELCHAR_CONFIG", fixture.root.join("telchar.toml"))
            .env("TELCHAR_DATABASE_URL", fixture.database.url())
            .env(
                "TELCHAR_GATEWAY_STORE_URI",
                "unix:///nix/var/nix/daemon-socket/socket",
            )
            .env(
                "TELCHAR_GATEWAY_GC_ROOT_DIRECTORY",
                fixture.root.join("gc-roots"),
            )
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(fs::File::create(fixture.root.join("restart.stderr")).unwrap());
        assert!(
            Command::new("kill")
                .args(["-TERM", &fixture.daemon.id().to_string()])
                .status()
                .unwrap()
                .success()
        );
        assert!(fixture.daemon.wait().unwrap().success());
        drop(export);
        let mut removed = vec![drv.clone()];
        removed.extend(
            worker
                .input_sources()
                .iter()
                .map(|path| std::str::from_utf8(path).unwrap().to_owned()),
        );
        let deleted = Command::new("nix-store")
            .args(["--option", "keep-derivations", "false"])
            .arg("--delete")
            .args(&removed)
            .output()
            .unwrap();
        if !deleted.status.success() {
            let roots = Command::new("nix-store")
                .args(["-q", "--roots"])
                .args(&removed)
                .output()
                .unwrap();
            let refs = Command::new("nix-store")
                .args(["-q", "--referrers"])
                .args(&removed)
                .output()
                .unwrap();
            panic!("{deleted:?}; roots={roots:?}; refs={refs:?}");
        }
        for path in &removed {
            assert!(
                !std::path::Path::new(path).exists(),
                "input remains: {path}"
            );
        }
        fixture.daemon = restart.spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !fixture.root.join("daemon.sock").exists() {
            assert!(Instant::now() < deadline, "restart socket unavailable");
            thread::sleep(Duration::from_millis(5));
        }
        fixture.frontend = fixture.spawn_frontend();
        let mut input = fixture.frontend.stdin.take().unwrap();
        let mut output = fixture.frontend.stdout.take().unwrap();
        complete_handshake(&mut input, &mut output);
        super::build_failure::send_failure_build(&mut input, &worker, "", false);
        if let Err(error) = read_build_status(&mut output, 2) {
            panic!(
                "{error}; restart: {}",
                fs::read_to_string(fixture.root.join("restart.stderr")).unwrap()
            );
        }
        drop(input);
        drop(output);
        assert!(fixture.frontend.wait().unwrap().success());
        fixture.finish();
    }
}

fn stored_dependency_build(fail: bool, collect: bool) {
    stored_dependency_request(fail, collect, 46);
}

#[test]
fn conflicting_cached_request_returns_protocol_error() {
    conflicting_cached_request(false, false);
}

#[test]
fn conflicting_cached_request_reports_secret_safe_identity_differences() {
    conflicting_cached_request(true, false);
}

#[test]
fn historical_structured_feature_omission_remains_a_cache_identity_conflict() {
    conflicting_cached_request(false, true);
}

fn conflicting_cached_request(private_fields: bool, omitted_structured_features: bool) {
    let expression = r#"let dependency = derivation { name = "telchar-cross-operation-input"; system = builtins.currentSystem; builder = "/bin/sh"; args = [ "-c" "printf input > $out" ]; }; in derivation { name = "telchar-cross-operation-cache"; system = builtins.currentSystem; builder = "/bin/sh"; inherit dependency; args = [ "-c" "printf cached > $out" ]; }"#.replace("telchar-cross-operation-", if private_fields { "telchar-private-field-conflict-" } else { "telchar-cross-operation-" });
    let expression = if omitted_structured_features {
        expression.replace("telchar-cross-operation-", "telchar-historical-features-")
            .replace("inherit dependency;", r#"inherit dependency; __structuredAttrs = true; requiredSystemFeatures = [ "big-parallel" ];"#)
            .replace("printf cached > $out", r#". \"$NIX_ATTRS_SH_FILE\"; printf cached > \"\${outputs[out]}\""#)
    } else {
        expression
    };
    let instantiated = Command::new("nix-instantiate")
        .args(["--store", "local", "--expr", &expression])
        .output()
        .unwrap();
    assert!(instantiated.status.success(), "{instantiated:?}");
    let drv = String::from_utf8(instantiated.stdout)
        .unwrap()
        .trim()
        .to_owned();
    let endpoint =
        telchar::store::GatewayStoreEndpoint::parse("unix:///nix/var/nix/daemon-socket/socket")
            .unwrap();
    let mut export = telchar::store::export::GatewayStoreExportBackend::new(endpoint);
    let dependencies = Command::new("nix-store")
        .args(["-q", "--references", &drv])
        .output()
        .unwrap();
    assert!(dependencies.status.success(), "{dependencies:?}");
    let dependency_paths = String::from_utf8(dependencies.stdout).unwrap();
    for path in dependency_paths
        .lines()
        .filter(|path| path.ends_with(".drv"))
    {
        let built = Command::new("nix-store")
            .args(["--realise", path, "--builders", ""])
            .output()
            .unwrap();
        assert!(built.status.success(), "{built:?}");
    }
    let target = telchar::backend::BackendTarget::new(
        "local",
        telchar::backend::BackendKind::Local,
        "x86_64-linux",
        if omitted_structured_features {
            vec!["big-parallel"]
        } else {
            vec![]
        },
    )
    .unwrap();
    let request = telchar::build::BuildRequest::load_stored(
        std::path::Path::new(&drv),
        &mut export,
        &[target],
    )
    .unwrap();
    let config_root = tempfile::tempdir().unwrap();
    let config = config_root.path().join("features.toml");
    fs::write(&config, "route_trivial_local = false\n[backends.local]\nname = \"local\"\nsystem = \"x86_64-linux\"\nsupported_features = [\"big-parallel\"]\nmaximum_concurrent_builds = 1\n").unwrap();
    if omitted_structured_features {
        assert_eq!(request.required_system_features(), ["big-parallel"]);
    }
    let mut fixture = FrontendFixture::spawn_multi_with_store(
        "unix:///nix/var/nix/daemon-socket/socket",
        [
            (
                "RUST_LOG",
                if private_fields || omitted_structured_features {
                    "info,telchar=debug"
                } else {
                    "info"
                }
                .to_owned(),
            ),
            ("OTEL_SDK_DISABLED", "true".to_owned()),
            ("TELCHAR_CONFIG", config.display().to_string()),
        ],
    );
    let mut input = fixture.frontend.stdin.take().unwrap();
    let mut output = fixture.frontend.stdout.take().unwrap();
    complete_handshake(&mut input, &mut output);
    super::build_failure::send_failure_build(&mut input, &request, "", false);
    read_build_success(&mut output).unwrap();
    let mut persisted = serde_json::to_value(&request).unwrap();
    for path in dependency_paths
        .lines()
        .filter(|path| !omitted_structured_features && path.ends_with(".drv"))
    {
        persisted["input_sources"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::to_value(path.as_bytes()).unwrap());
    }
    if omitted_structured_features {
        persisted["required_system_features"] = serde_json::json!([]);
    }
    if private_fields {
        persisted["arguments"] =
            serde_json::to_value([b"private-argument-sentinel".to_vec()]).unwrap();
        persisted["environment"].as_array_mut().unwrap().push(
            serde_json::to_value((b"PRIVATE_KEY_SENTINEL", b"private-value-sentinel")).unwrap(),
        );
    }
    let persisted: telchar::build::BuildRequest = serde_json::from_value(persisted).unwrap();
    let mut database = fixture.database.connect();
    database.execute("UPDATE shared_builds SET build_request=$1::text::jsonb, request_digest=$2 WHERE derivation_path=$3", &[&serde_json::to_string(&persisted).unwrap(), &&persisted.shared_build_digest()[..], &drv]).unwrap();
    let primary_session: String = database
        .query_one(
            "SELECT session_id FROM protocol_sessions WHERE state='open'",
            &[],
        )
        .unwrap()
        .get(0);
    let concurrent = private_fields.then(|| {
        let mut peer = fixture.spawn_frontend();
        let mut peer_input = peer.stdin.take().unwrap();
        let mut peer_output = peer.stdout.take().unwrap();
        complete_handshake(&mut peer_input, &mut peer_output);
        let peer_session: String = database
            .query_one(
                "SELECT session_id FROM protocol_sessions WHERE state='open' AND session_id != $1",
                &[&primary_session],
            )
            .unwrap()
            .get(0);
        let mut peer_request = serde_json::to_value(&request).unwrap();
        peer_request["arguments"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::to_value(b"other-request-argument").unwrap());
        let peer_request: telchar::build::BuildRequest =
            serde_json::from_value(peer_request).unwrap();
        let digest = peer_request.shared_build_digest();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let peer_barrier = barrier.clone();
        let handle = thread::spawn(move || {
            peer_barrier.wait();
            super::build_failure::send_failure_build(&mut peer_input, &peer_request, "", false);
            assert_eq!(read_integer(&mut peer_output), STDERR_ERROR);
            assert_eq!(read_string(&mut peer_output), "Error");
            assert_eq!(read_integer(&mut peer_output), 0);
            assert_eq!(read_string(&mut peer_output), "Error");
            assert_eq!(
                read_string(&mut peer_output),
                "cached build metadata could not be validated"
            );
            assert_eq!(read_integer(&mut peer_output), 0);
            assert_eq!(read_integer(&mut peer_output), 0);
            drop(peer_input);
            drop(peer_output);
            assert!(peer.wait().unwrap().success());
        });
        (peer_session, digest, barrier, handle)
    });
    if let Some((_, _, barrier, _)) = &concurrent {
        barrier.wait();
    }
    super::build_failure::send_failure_build(&mut input, &request, &format!("{drv}!out"), true);
    let mut frame = [0; 8];
    let response = output.read_exact(&mut frame);
    if let Err(error) = response {
        drop(input);
        drop(output);
        let diagnostic = fixture.finish();
        panic!("cached response failed: {error}; daemon diagnostic: {diagnostic}");
    }
    assert_eq!(u64::from_le_bytes(frame), nix_worker_protocol::STDERR_ERROR);
    assert_eq!(read_string(&mut output), "Error");
    assert_eq!(read_integer(&mut output), 0);
    assert_eq!(read_string(&mut output), "Error");
    assert_eq!(
        read_string(&mut output),
        "cached build metadata could not be validated"
    );
    // Drain the complete structured error before closing the frontend's stdout.
    // These fields are the source-position and trace counts, even when empty.
    assert_eq!(read_integer(&mut output), 0);
    assert_eq!(read_integer(&mut output), 0);
    drop(input);
    drop(output);
    let status = fixture.frontend.wait().unwrap();
    let concurrent = concurrent.map(|(session, digest, _, handle)| {
        handle.join().unwrap();
        (session, digest)
    });
    if omitted_structured_features {
        let retained = telchar::persistence::read_shared_build(fixture.database.url(), &drv)
            .unwrap()
            .unwrap();
        assert_eq!(retained.build_request.as_ref(), Some(&persisted));
        assert_eq!(retained.request_digest, persisted.shared_build_digest());
        assert_eq!(
            retained.state,
            telchar::persistence::SharedBuildState::Succeeded
        );
    }
    let diagnostic = fixture.finish();
    assert!(status.success(), "{status}: {diagnostic}");
    if omitted_structured_features {
        let mismatch = diagnostic
            .lines()
            .find(|line| line.contains("event=\"worker.build.cache_identity_mismatch\""))
            .expect("historical omission rejected");
        assert!(
            mismatch.contains("differing_fields=[\"required_system_features\"]"),
            "{mismatch}"
        );
        assert!(
            mismatch.contains("incoming_only_input_count=Some(0)"),
            "{mismatch}"
        );
        assert!(
            mismatch.contains("persisted_only_input_count=Some(0)"),
            "{mismatch}"
        );
        assert!(
            mismatch.contains("digest_matches=false request_matches=false"),
            "{mismatch}"
        );
        return;
    }

    if let Some((peer_session, peer_digest)) = concurrent {
        let mismatch_lines = diagnostic
            .lines()
            .filter(|line| line.contains("event=\"worker.build.cache_identity_mismatch\""))
            .collect::<Vec<_>>();
        assert_eq!(mismatch_lines.len(), 2, "{diagnostic}");
        for (session, digest) in [
            (&primary_session, request.shared_build_digest()),
            (&peer_session, peer_digest),
        ] {
            let line = mismatch_lines
                .iter()
                .find(|line| line.contains(&format!("session_id=\"{session}\"")))
                .expect("mismatch must identify its own session");
            let hex = digest
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>();
            assert!(line.contains(&format!("incoming_digest={hex}")), "{line}");
            assert!(line.contains("trace_id=none"), "{line}");
        }
        for line in diagnostic
            .lines()
            .filter(|line| line.contains("event=\"worker.build.cache_decision\""))
        {
            assert!(
                line.contains(&format!("session_id=\"{primary_session}\""))
                    || line.contains(&format!("session_id=\"{peer_session}\"")),
                "{line}"
            );
        }
    }
    for event in [
        "worker.build.cache_decision",
        "worker.build.execution_outcome",
        "worker.response.boundary",
        "worker.build.input_normalization",
    ] {
        assert_eq!(
            diagnostic.contains(event),
            private_fields,
            "{event}: {diagnostic}"
        );
    }
    if private_fields {
        for reason in [
            "reason=\"no-record\"",
            "reason=\"identity-mismatch\"",
            "outcome=\"succeeded\"",
            "outcome=\"rejected\"",
        ] {
            assert!(diagnostic.contains(reason), "{reason}: {diagnostic}");
        }
    }
    let mismatch = diagnostic
        .lines()
        .find(|line| {
            line.contains("event=\"worker.build.cache_identity_mismatch\"")
                && line.contains(&format!("session_id=\"{primary_session}\""))
        })
        .expect("identity mismatch diagnostic");
    let fields = if private_fields {
        "differing_fields=[\"input_sources\", \"arguments\", \"environment\"]"
    } else {
        "differing_fields=[\"input_sources\"]"
    };
    assert!(mismatch.contains(fields), "{mismatch}");
    assert!(
        mismatch.contains(&format!(
            "incoming_input_count={}",
            request.input_sources().len()
        )),
        "{mismatch}"
    );
    assert!(
        mismatch.contains(&format!(
            "persisted_input_count=Some({})",
            persisted.input_sources().len()
        )),
        "{mismatch}"
    );
    assert!(
        mismatch.contains("incoming_only_input_count=Some(0)"),
        "{mismatch}"
    );
    assert!(
        mismatch.contains("persisted_only_input_count=Some(1)"),
        "{mismatch}"
    );
    let digest_hex = |request: &telchar::build::BuildRequest| {
        request
            .shared_build_digest()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    };
    assert!(
        mismatch.contains(&format!("incoming_digest={}", digest_hex(&request))),
        "{mismatch}"
    );
    assert!(
        mismatch.contains(&format!("persisted_digest={}", digest_hex(&persisted))),
        "{mismatch}"
    );
    for secret in [
        "PRIVATE_KEY_SENTINEL",
        "private-value-sentinel",
        "private-argument-sentinel",
    ] {
        assert!(!diagnostic.contains(secret), "private request data leaked");
    }
}

fn stored_dependency_request(fail: bool, collect: bool, operation: u64) {
    stored_dependency_options(fail, collect, operation, false);
}

#[test]
fn single_target_keep_going_preserves_first_failure() {
    stored_dependency_options(true, false, 46, true);
}

fn stored_dependency_options(fail: bool, collect: bool, operation: u64, keep_going: bool) {
    let root = tempfile::tempdir().unwrap();
    let expression = r#"
      let dependency = derivation {
        name = "telchar-cold-stored-dependency";
        system = builtins.currentSystem;
        builder = "/bin/sh";
        args = [ "-c" "printf dependency > $out" ];
      }; in derivation {
        name = "telchar-cold-stored-root";
        system = builtins.currentSystem;
        builder = "/bin/sh";
        inherit dependency;
        args = [ "-c" "read value < $dependency; printf '%s-root' $value > $out" ];
      }
    "#;
    let expression = if collect {
        let release = root.path().join("release");
        format!(
            r#"let
          dependency = derivation {{ name = "telchar-cold-stored-dependency"; system = builtins.currentSystem; builder = "/bin/sh"; args = [ "-c" "printf dependency > $out" ]; }};
          candidates = builtins.genList (index: derivation {{ name = "telchar-cold-stored-sibling-${{toString index}}"; system = builtins.currentSystem; builder = "/bin/sh"; args = [ "-c" "while [ ! -e {} ]; do :; done; printf sibling > $out" ]; }}) 64;
          sibling = builtins.head (builtins.filter (candidate: builtins.lessThan dependency.drvPath candidate.drvPath) candidates);
        in derivation {{ name = "telchar-cold-stored-root"; system = builtins.currentSystem; builder = "/bin/sh"; inherit dependency sibling; args = [ "-c" "read value < $dependency; printf '%s-root' $value > $out" ]; }}"#,
            release.display()
        )
    } else {
        expression.to_owned()
    };
    let dependency_name = if collect {
        "telchar-gc-stored-dependency"
    } else {
        "telchar-cold-stored-dependency"
    };
    let expression = expression.replace("telchar-cold-stored-dependency", dependency_name);
    let expression = if keep_going {
        expression.replace("telchar-cold-stored-root", "telchar-keep-going-root")
    } else {
        expression
    };
    let expression = if operation == 9 {
        expression.replace("telchar-cold-stored-", "telchar-build-paths-")
    } else {
        expression
    };
    let dependency_name = if operation == 9 {
        "telchar-build-paths-dependency"
    } else {
        dependency_name
    };
    let expression = expression.replace(
        "printf dependency > $out",
        if fail {
            "exit 7"
        } else {
            "printf dependency > $out"
        },
    );
    let instantiated = Command::new("nix-instantiate")
        .args(["--store", "local", "--expr", &expression])
        .output()
        .unwrap();
    assert!(instantiated.status.success(), "{instantiated:?}");
    let drv = String::from_utf8(instantiated.stdout)
        .unwrap()
        .trim()
        .to_owned();
    let dependency = Command::new("nix-store")
        .args(["-q", "--references", &drv])
        .output()
        .unwrap();
    assert!(dependency.status.success(), "{dependency:?}");
    let dependency = String::from_utf8(dependency.stdout)
        .unwrap()
        .lines()
        .find(|path| path.ends_with(&format!("-{dependency_name}.drv")))
        .unwrap()
        .to_owned();
    let config = root.path().join("config.toml");
    fs::write(&config, "route_trivial_local = false\ndirect_store_max_concurrent_nodes = 1\n[scheduling.default]\nmaximum_queued_builds = 16\nmaximum_active_builds = 1\n[backends.local]\nname = \"local\"\nsystem = \"x86_64-linux\"\nmaximum_concurrent_builds = 1\n").unwrap();
    let mut fixture = FrontendFixture::spawn_multi_with_store(
        "unix:///nix/var/nix/daemon-socket/socket",
        [
            ("TELCHAR_CONFIG", config.display().to_string()),
            ("RUST_LOG", "info,telchar=debug".to_owned()),
        ],
    );
    let mut input = fixture.frontend.stdin.take().unwrap();
    let mut output = fixture.frontend.stdout.take().unwrap();
    complete_handshake(&mut input, &mut output);
    if keep_going {
        write_integer(&mut input, 19);
        for value in [0, 1, 0, 0, 1, 0, 1, 7, 0, 0, 1, 0, 0] {
            write_integer(&mut input, value);
        }
        input.flush().unwrap();
        assert_eq!(read_integer(&mut output), STDERR_LAST);
    }
    write_integer(&mut input, operation);
    write_integer(&mut input, 1);
    write_string(&mut input, format!("{drv}!out").as_bytes());
    write_integer(&mut input, 0);
    input.flush().unwrap();
    if collect {
        let sibling = Command::new("nix-store")
            .args(["-qR", &drv])
            .output()
            .unwrap();
        assert!(sibling.status.success(), "{sibling:?}");
        let sibling = String::from_utf8(sibling.stdout)
            .unwrap()
            .lines()
            .find(|path| path.contains("-telchar-cold-stored-sibling-") && path.ends_with(".drv"))
            .unwrap()
            .to_owned();
        wait_for_path_state_for(
            fixture.database.url(),
            &sibling,
            telchar::persistence::SharedBuildState::Running,
            Duration::from_secs(10),
        );
        let mut retention = telchar::store::retention::NixStoreRetentionBackend::new(
            "unix:///nix/var/nix/daemon-socket/socket",
            fixture.root.join("gc-roots"),
        )
        .unwrap();
        telchar::store::retention::reconcile_output_retention(
            fixture.database.url(),
            &mut retention,
            SystemTime::now() + Duration::from_secs(86400),
        )
        .unwrap();
        let output = Command::new("nix-store")
            .args(["-q", "--outputs", &dependency])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let dependency_output = String::from_utf8(output.stdout).unwrap().trim().to_owned();
        let gc = Command::new("nix-store")
            .args(["--delete", &dependency_output])
            .output()
            .unwrap();
        assert!(
            !gc.status.success(),
            "graph prerequisite must remain live: {gc:?}"
        );
        let diagnostic = String::from_utf8(gc.stderr).unwrap();
        assert!(diagnostic.contains("is still alive"), "{diagnostic}");
        assert_eq!(fs::read(&dependency_output).unwrap(), b"dependency");
        fs::write(root.path().join("release"), b"release").unwrap();
    }
    while read_integer(&mut output) == nix_worker_protocol::STDERR_NEXT {
        read_string(&mut output);
    }
    if operation == 9 && fail {
        assert_eq!(read_string(&mut output), "Error");
        assert_eq!(read_integer(&mut output), 0);
        assert_eq!(read_string(&mut output), "Error");
        assert!(!read_string(&mut output).is_empty());
        assert_eq!(read_integer(&mut output), 0);
        assert_eq!(read_integer(&mut output), 0);
    } else {
        assert_eq!(read_integer(&mut output), 1);
    }
    if operation == 46 {
        assert_eq!(read_string(&mut output), format!("{drv}!out"));
        assert_eq!(read_integer(&mut output), if fail { 3 } else { 0 });
        let message = read_string(&mut output);
        if fail {
            assert!(!message.is_empty());
        } else {
            assert!(message.is_empty());
        }
        read_result_tail(&mut output, usize::from(!fail));
    }
    if !fail {
        write_integer(&mut input, 41);
        write_string(&mut input, drv.as_bytes());
        input.flush().unwrap();
        assert_eq!(read_integer(&mut output), STDERR_LAST);
        assert_eq!(read_integer(&mut output), 1);
        assert_eq!(read_string(&mut output), "out");
        let path = read_string(&mut output);
        assert_eq!(fs::read(&path).unwrap(), b"dependency-root");
        write_integer(&mut input, 38);
        write_string(&mut input, path.as_bytes());
        input.flush().unwrap();
        assert_eq!(read_integer(&mut output), STDERR_LAST);
        let expected_nar = regular_nar(b"dependency-root");
        let mut actual_nar = vec![0; expected_nar.len()];
        output.read_exact(&mut actual_nar).unwrap();
        assert_eq!(actual_nar, expected_nar);
        write_integer(&mut input, 10);
        write_string(&mut input, path.as_bytes());
        input.flush().unwrap();
        assert_eq!(read_integer(&mut output), STDERR_LAST);
        assert_eq!(read_integer(&mut output), 1);
    }
    if fail && !keep_going {
        let mut byte = [0];
        assert_eq!(
            output.read(&mut byte).unwrap(),
            0,
            "failed graph closes protocol"
        );
    } else {
        write_integer(&mut input, 31);
        write_integer(&mut input, 0);
        write_integer(&mut input, 0);
        input.flush().unwrap();
        assert_eq!(read_integer(&mut output), STDERR_LAST);
        assert_eq!(
            read_integer(&mut output),
            0,
            "one terminal response per graph"
        );
    }
    // Each dependency must have its own fenced durable execution, not a daemon-only build.
    for path in [&dependency, &drv] {
        let build = telchar::persistence::read_shared_build(fixture.database.url(), path).unwrap();
        if fail && path == &drv {
            assert!(
                build.is_none(),
                "failed prerequisite must prevent parent admission"
            );
            continue;
        }
        let build = build.expect("stored build has a Telchar execution");
        assert_eq!(
            build.state,
            if fail {
                telchar::persistence::SharedBuildState::Failed
            } else {
                telchar::persistence::SharedBuildState::Succeeded
            }
        );
        assert_eq!(build.backend_name, "local");
    }
    drop(input);
    drop(output);
    let stderr = fixture.finish();
    assert!(!stderr.contains("gateway.stored_build.failed"), "{stderr}");
    if !fail {
        assert!(stderr.contains("worker.transfer.boundary"), "{stderr}");
        assert!(stderr.contains("channel=\"download\""), "{stderr}");
        assert!(
            stderr.contains("channel=\"direct-build-result\""),
            "{stderr}"
        );
    }
    for event in [
        "worker.graph.started",
        "worker.graph.readiness",
        "worker.graph.node_ready",
        "worker.graph.node_completed",
        "worker.graph.completed",
        "worker.response.boundary",
    ] {
        assert!(stderr.contains(event), "{event}: {stderr}");
    }
    assert!(
        stderr.contains(if fail {
            "outcome=\"build-failed\""
        } else {
            "outcome=\"succeeded\""
        }),
        "{stderr}"
    );
}

#[test]
fn cold_dependency_cache_miss_reports_one_graph_summary_without_warning() {
    let instantiated = Command::new("nix-instantiate")
        .args(["--store", "local", "--expr", r#"let dependency = derivation { name = "cold-summary-dependency"; system = builtins.currentSystem; builder = "/bin/sh"; args = [ "-c" "printf dependency > $out" ]; }; in derivation { name = "cold-summary-root"; system = builtins.currentSystem; builder = "/bin/sh"; inherit dependency; args = [ "-c" "read value < $dependency; printf %s $value > $out" ]; }"#])
        .output().unwrap();
    assert!(instantiated.status.success(), "{instantiated:?}");
    let drv = String::from_utf8(instantiated.stdout)
        .unwrap()
        .trim()
        .to_owned();
    let mut fixture = FrontendFixture::spawn_multi_with_store(
        "unix:///nix/var/nix/daemon-socket/socket",
        [
            ("OTEL_SDK_DISABLED", "true".to_owned()),
            ("RUST_LOG", "info,telchar=debug".to_owned()),
        ],
    );
    let mut input = fixture.frontend.stdin.take().unwrap();
    let mut output = fixture.frontend.stdout.take().unwrap();
    complete_handshake(&mut input, &mut output);
    write_integer(&mut input, 9);
    write_integer(&mut input, 1);
    write_string(&mut input, format!("{drv}!out").as_bytes());
    write_integer(&mut input, 0);
    input.flush().unwrap();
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
    drop(input);
    drop(output);
    assert!(fixture.frontend.wait().unwrap().success());
    let diagnostic = fixture.finish();
    let summaries = diagnostic
        .lines()
        .filter(|line| line.contains("gateway.stored_graph.substitution_completed"))
        .collect::<Vec<_>>();
    assert_eq!(summaries.len(), 1, "{diagnostic}");
    assert!(
        summaries[0].contains("attempted=1 hits=0 misses=1 errors=0"),
        "{diagnostic}"
    );
    assert!(
        !diagnostic.contains("store.daemon.operation_failed"),
        "{diagnostic}"
    );
    assert!(
        !diagnostic.contains("substitution_missed"),
        "normal misses are trace-only: {diagnostic}"
    );
}
