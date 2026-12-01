//! Tests attachment and output validation ordering before terminal results.

use super::*;

#[test]
fn build_request_attachment_precedes_helper_and_detaches_after_response() {
    attachment_completion(false);
}

#[test]
fn publication_wait_gates_leader_and_follower_on_one_hook() {
    attachment_completion(true);
}

fn attachment_completion(wait: bool) {
    let root = std::env::temp_dir().join(format!(
        "telchar-operation-attachment-order-{}-{}",
        std::process::id(),
        FIXTURE_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir(&root).expect("fixture root creates");
    let helper = root.join("build-helper");
    let request_path = root.join("request-id");
    let started = root.join("helper-started");
    let complete = root.join("complete-helper");
    let published = root.join("published");
    let publisher = root.join("publish");
    let release_publication = root.join("release-publication");
    fs::write(
        &publisher,
        format!(
            "#!/bin/sh\ncat >> '{}'\nwhile [ ! -e '{}' ]; do sleep 0.01; done\n",
            published.display(),
            release_publication.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&publisher, fs::Permissions::from_mode(0o700)).unwrap();
    if !wait {
        fs::write(&release_publication, b"release").unwrap();
    }
    let config = root.join("config.toml");
    fs::write(&config, format!("route_trivial_local = false\n[backends.local]\nname = \"local\"\nsystem = \"x86_64-linux\"\nmaximum_concurrent_builds = 1\n[post_build_hook]\nexecutable = \"{}\"\ntimeout_seconds = 10\nmaximum_input_bytes = 1024\nwait = {wait}\nwait_timeout_seconds = 10\n", publisher.display())).unwrap();
    fs::write(
        &helper,
        format!(
            "#!/bin/sh\nset -eu\ncat > '{}'\nprintf started > '{}'\nwhile [ ! -e '{}' ]; do sleep 0.01; done\nprintf '{{\"version\":1,\"success\":true,\"status\":\"built\",\"outputs\":[[\"out\",\"/nix/store/11111111111111111111111111111111-telchar-build-derivation-contract\"]]}}\\n'\n",
            request_path.display(),
            started.display(),
            complete.display(),
        ),
    )
    .expect("helper writes");
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).expect("helper executable");
    let mut fixture = FrontendFixture::spawn_multi_with_store(
        "unix:///fixed-gateway.sock",
        [
            ("TELCHAR_TEST_BUILD_HELPER", helper.display().to_string()),
            ("TELCHAR_CONFIG", config.display().to_string()),
            (
                "RUST_LOG",
                if wait { "info,telchar=debug" } else { "info" }.to_owned(),
            ),
        ],
    );
    let child = &mut fixture.frontend;
    let mut input = child.stdin.take().expect("server input");
    let mut output = child.stdout.take().expect("server output");
    complete_handshake(&mut input, &mut output);
    write_build_derivation_request(&mut input, "x86_64-linux", 0);
    input.flush().expect("BuildDerivation request flushes");

    let deadline = Instant::now() + Duration::from_secs(2);
    while !started.exists() {
        assert!(Instant::now() < deadline, "helper did not start");
        thread::sleep(Duration::from_millis(5));
    }
    let helper_request: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&request_path).expect("helper request reads"))
            .expect("helper request is JSON");
    let request_id = helper_request["request_id"]
        .as_str()
        .expect("helper request ID is a string");
    let session_id = fixture
        .database
        .connect()
        .query_one(
            "SELECT session_id FROM request_attachments WHERE request_id = $1",
            &[&request_id],
        )
        .expect("attachment exists before helper result")
        .get::<_, String>(0);
    assert_eq!(
        telchar::persistence::read_request_attachment(
            fixture.database.url(),
            &session_id,
            request_id
        )
        .expect("attachment reads")
        .expect("attachment exists")
        .state,
        telchar::persistence::RequestAttachmentState::Attached
    );
    assert_eq!(
        telchar::persistence::read_protocol_session(fixture.database.url(), &session_id)
            .expect("session reads")
            .expect("session exists")
            .state,
        telchar::persistence::ProtocolSessionState::Open
    );
    assert_active_derivation_lease(&fixture.database, request_id);

    let mut reused = Command::new(env!("CARGO_BIN_EXE_telchar"))
        .arg("serve-stdio")
        .env("TELCHAR_CONFIG", fixture.root.join("telchar.toml"))
        .env("TELCHAR_IPC_SOCKET", fixture.root.join("daemon.sock"))
        .env("TELCHAR_AUTHENTICATED_KEY", "SHA256:fixture")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut reused_input = reused.stdin.take().unwrap();
    let mut reused_output = reused.stdout.take().unwrap();
    complete_handshake(&mut reused_input, &mut reused_output);
    write_build_derivation_request(&mut reused_input, "x86_64-linux", 0);
    reused_input.flush().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while fixture
        .database
        .connect()
        .query_one("SELECT count(*) FROM request_attachments", &[])
        .unwrap()
        .get::<_, i64>(0)
        < 2
    {
        assert!(Instant::now() < deadline, "follower did not attach");
        thread::sleep(Duration::from_millis(10));
    }
    let derivation_path =
        "/nix/store/00000000000000000000000000000000-telchar-build-derivation-contract.drv";
    telchar::persistence::collect_shared_build(fixture.database.url(), derivation_path).unwrap();
    let hook_delivery_database = telchar::persistence::Database::connect(fixture.database.url())
        .unwrap()
        .with_post_build_hooks(true);
    for root in telchar::persistence::prepare_post_build_hook_roots(
        &hook_delivery_database,
        derivation_path,
    )
    .unwrap()
    {
        std::os::unix::fs::symlink(
            &root.store_path,
            fixture.root.join("gc-roots").join(root.lease_id()),
        )
        .unwrap();
        telchar::persistence::retain_post_build_hook_root(&hook_delivery_database, &root).unwrap();
    }
    telchar::persistence::complete_shared_build_success(
        &hook_delivery_database, derivation_path,
        &serde_json::json!({"status":"built","outputs":[{"name":"out","path":"/nix/store/11111111111111111111111111111111-telchar-build-derivation-contract"}]}),
        Duration::from_secs(60),
    ).unwrap();
    fs::write(&complete, b"complete").expect("helper completion releases");
    if wait {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !published.exists() {
            assert!(Instant::now() < deadline, "publisher did not start");
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            read_integer(&mut reused_output),
            nix_worker_protocol::STDERR_NEXT
        );
        assert_eq!(
            read_string(&mut reused_output),
            "identical build already in progress\n"
        );
        let (sender, receiver) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let frame = read_integer(&mut output);
            sender.send((frame, output)).unwrap();
        });
        let (follower_sender, follower_receiver) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let frame = read_integer(&mut reused_output);
            follower_sender.send((frame, reused_output)).unwrap();
        });
        // No response can also mean validation is still running. Observe both
        // publication waiters before releasing the hook, rather than racing their
        // first database status query against a fixed no-response interval.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let diagnostic = fs::read_to_string(fixture.root.join("daemon.stderr")).unwrap();
            let pending_waiters = diagnostic
                .lines()
                .filter(|line| {
                    line.contains("event=\"publication.wait.decision\"")
                        && line.contains("reason=\"delivery-pending\"")
                })
                .count();
            if pending_waiters == 2 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "leader and follower did not reach publication wait: {diagnostic}"
            );
            thread::sleep(Duration::from_millis(10));
        }
        assert!(matches!(
            receiver.recv_timeout(Duration::from_millis(100)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        assert!(matches!(
            follower_receiver.recv_timeout(Duration::from_millis(100)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        fs::write(&release_publication, b"release").unwrap();
        let (frame, stream) = receiver.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(frame, STDERR_LAST);
        output = stream;
        let (frame, stream) = follower_receiver
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        assert_eq!(frame, STDERR_LAST);
        reused_output = stream;
    } else {
        assert_eq!(read_integer(&mut output), STDERR_LAST);
    }
    assert_eq!(read_integer(&mut output), 0, "Built status");
    assert_eq!(read_string(&mut output), "", "empty build error message");
    for _ in 0..6 {
        read_integer(&mut output);
    }
    let count = read_integer(&mut output);
    for _ in 0..count {
        read_string(&mut output);
        read_string(&mut output);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while !published.exists() {
        assert!(
            Instant::now() < deadline,
            "callback-completed build was not published"
        );
        thread::sleep(Duration::from_millis(10));
    }
    drop(input);
    drop(output);
    assert!(child.wait().unwrap().success());
    let input = reused_input;
    let mut output = reused_output;
    if !wait {
        assert_eq!(read_integer(&mut output), nix_worker_protocol::STDERR_NEXT);
        assert_eq!(
            read_string(&mut output),
            "identical build already in progress\n"
        );
        assert_eq!(read_integer(&mut output), STDERR_LAST);
    }
    assert_eq!(read_integer(&mut output), 0);
    assert_eq!(read_string(&mut output), "");
    for _ in 0..6 {
        read_integer(&mut output);
    }
    let count = read_integer(&mut output);
    for _ in 0..count {
        read_string(&mut output);
        read_string(&mut output);
    }
    drop(input);
    drop(output);
    let status = reused.wait().expect("Telchar exits");
    let mut stderr = String::new();
    reused
        .stderr
        .as_mut()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert!(
        status.success(),
        "frontend: {stderr}; daemon: {}",
        fs::read_to_string(fixture.root.join("daemon.stderr")).unwrap()
    );
    assert_eq!(
        telchar::persistence::read_request_attachment(
            fixture.database.url(),
            &session_id,
            request_id
        )
        .expect("attachment reads")
        .expect("attachment exists")
        .state,
        telchar::persistence::RequestAttachmentState::Detached
    );
    assert_released_derivation_lease(&fixture.database, request_id);
    let mut database = fixture.database.connect();
    let output_leases = database
        .query(
            "SELECT lease_id, store_path, purpose, state FROM store_leases WHERE owner_id = $1 AND purpose = 'output' ORDER BY lease_id",
            &[&request_id],
        )
        .expect("output leases read");
    assert_eq!(
        output_leases.len(),
        1,
        "successful build has one output lease"
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while !published.exists() {
        assert!(
            Instant::now() < deadline,
            "callback-completed build was not published"
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(fs::read_to_string(&published).unwrap().lines().count(), 1);
    let output_lease_id = output_leases[0].get::<_, String>(0);
    assert_eq!(
        output_leases[0].get::<_, String>(1),
        "/nix/store/11111111111111111111111111111111-telchar-build-derivation-contract"
    );
    assert_eq!(output_leases[0].get::<_, String>(2), "output");
    assert_eq!(output_leases[0].get::<_, String>(3), "active");
    assert_eq!(
        fs::read_link(fixture.root.join("gc-roots").join(output_lease_id))
            .expect("output root reads"),
        PathBuf::from(
            "/nix/store/11111111111111111111111111111111-telchar-build-derivation-contract"
        )
    );
    assert_eq!(
        database
            .query_one(
                "SELECT count(*) FROM store_leases WHERE owner_id = $1 AND purpose IN ('derivation', 'input') AND state = 'active'",
                &[&request_id],
            )
            .expect("active request lease count reads")
            .get::<_, i64>(0),
        0,
        "successful cleanup retained derivation or input leases"
    );
    let stderr = fixture.finish();
    if wait {
        for event in [
            "publication.wait.started",
            "publication.wait.completed",
            "publication.delivery.started",
            "publication.delivery.completed",
            "worker.build.request_linked",
            "shared_build.follower.linked",
            "worker.response.boundary",
        ] {
            assert!(stderr.contains(event), "{event}: {stderr}");
        }
        assert!(stderr.contains("reason=\"delivery-pending\""), "{stderr}");
        assert!(stderr.contains("reason=\"acknowledged\""), "{stderr}");
        assert!(stderr.contains(&session_id), "{stderr}");
        assert!(stderr.contains(request_id), "{stderr}");
    } else {
        assert!(!stderr.contains("publication.wait.started"), "{stderr}");
        assert!(!stderr.contains(&session_id), "{stderr}");
        assert!(!stderr.contains(request_id), "{stderr}");
    }
    fs::remove_dir_all(root).expect("fixture cleans");
}

#[test]
fn publication_failure_warns_or_fails_and_timeout_is_bounded() {
    for (wait, policy, timeout) in [
        (true, "warn", false),
        (true, "fail", false),
        (true, "warn", true),
        (true, "fail", true),
        (false, "fail", false),
    ] {
        let collector = collector::start_collector();
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config.toml");
        let helper = root.path().join("build");
        let publisher = root.path().join("publish");
        let release = root.path().join("release");
        fs::write(&helper, "#!/bin/sh\ncat >/dev/null\nprintf '{\"version\":1,\"success\":true,\"status\":\"built\",\"outputs\":[[\"out\",\"/nix/store/11111111111111111111111111111111-telchar-build-derivation-contract\"]]}\\n'\n").unwrap();
        let command = if timeout {
            format!(
                "while [ ! -e '{}' ]; do sleep 0.01; done",
                release.display()
            )
        } else {
            "exit 7".to_owned()
        };
        fs::write(
            &publisher,
            format!("#!/bin/sh\ncat >/dev/null\n{command}\n"),
        )
        .unwrap();
        for path in [&helper, &publisher] {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        fs::write(&config, format!("route_trivial_local = false\n[backends.local]\nname = \"local\"\nsystem = \"x86_64-linux\"\nmaximum_concurrent_builds = 1\n[post_build_hook]\nexecutable = \"{}\"\nwait = {wait}\nwait_timeout_seconds = 1\non_failure = \"{policy}\"\ntimeout_seconds = 10\n", publisher.display())).unwrap();
        let mut fixture = FrontendFixture::spawn_with_store(
            None,
            "unix:///fixed-gateway.sock",
            [
                ("TELCHAR_CONFIG", config.display().to_string()),
                ("TELCHAR_TEST_BUILD_HELPER", helper.display().to_string()),
                ("OTEL_EXPORTER_OTLP_ENDPOINT", collector.endpoint()),
                ("OTEL_EXPORTER_OTLP_PROTOCOL", "grpc".to_owned()),
                ("RUST_LOG", "info,telchar=debug".to_owned()),
            ],
        );
        let mut input = fixture.frontend.stdin.take().unwrap();
        let mut output = fixture.frontend.stdout.take().unwrap();
        complete_handshake(&mut input, &mut output);
        write_build_derivation_request(&mut input, "x86_64-linux", 0);
        input.flush().unwrap();
        let message = if timeout {
            "post-build publication timed out"
        } else {
            "post-build publication failed"
        };
        if wait && policy == "warn" {
            assert_eq!(read_integer(&mut output), nix_worker_protocol::STDERR_NEXT);
            assert_eq!(read_string(&mut output), format!("warning: {message}\n"));
        }
        assert_eq!(read_integer(&mut output), STDERR_LAST);
        assert_eq!(
            read_integer(&mut output),
            if wait && policy == "fail" { 9 } else { 0 }
        );
        assert_eq!(
            read_string(&mut output),
            if wait && policy == "fail" {
                message
            } else {
                ""
            }
        );
        for _ in 0..6 {
            read_integer(&mut output);
        }
        for _ in 0..read_integer(&mut output) {
            read_string(&mut output);
            read_string(&mut output);
        }
        let state: String = fixture
            .database
            .connect()
            .query_one("SELECT state FROM shared_builds", &[])
            .unwrap()
            .get(0);
        assert_eq!(
            state, "succeeded",
            "publication policy cannot invalidate gateway outputs"
        );
        fs::write(&release, b"release").unwrap();
        drop(input);
        drop(output);
        assert!(fixture.frontend.wait().unwrap().success());
        assert!(fixture.wait_for_daemon().status.success());
        if wait {
            collector.assert_counter("telchar.post_build_hook.wait_failures", policy, 1);
        }
        let diagnostics = fixture.finish();
        if wait {
            let execution = diagnostics
                .lines()
                .find(|line| line.contains("event=\"worker.build.execution_outcome\""))
                .expect("pre-publication execution outcome");
            assert!(execution.contains("outcome=\"succeeded\""), "{execution}");
            assert!(
                !diagnostics.contains("worker.build.node_outcome"),
                "ambiguous pre-publication outcome: {diagnostics}"
            );
            let response = diagnostics
                .lines()
                .find(|line| {
                    line.contains("event=\"worker.response.boundary\"")
                        && line.contains("phase=\"start\"")
                })
                .expect("client response outcome");
            assert!(
                response.contains(if policy == "fail" {
                    "outcome=\"build-failed\""
                } else {
                    "outcome=\"succeeded\""
                }),
                "{response}"
            );
            assert!(
                diagnostics.contains("publication.wait.completed"),
                "{diagnostics}"
            );
            assert!(
                diagnostics.contains("reason=\"wait-failed\""),
                "{diagnostics}"
            );
            assert!(
                diagnostics.contains(if timeout {
                    "TimedOut"
                } else {
                    "reason=\"delivery-failed\""
                }),
                "{diagnostics}"
            );
        }
        if wait && !timeout {
            assert!(
                diagnostics.contains("post_build_hooks.attempt_failed"),
                "{diagnostics}"
            );
        }
    }
}

#[test]
fn missing_expected_output_fails_before_result_and_releases_request_state() {
    let collector = collector::start_collector();
    let root = std::env::temp_dir().join(format!(
        "telchar-operation-missing-output-{}-{}",
        std::process::id(),
        FIXTURE_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir(&root).expect("fixture root creates");
    let helper = root.join("build-helper");
    let request_path = root.join("request.json");
    fs::write(
        &helper,
        format!(
            "#!/bin/sh\nset -eu\ncat > '{}'\nprintf '{{\"version\":1,\"success\":true,\"status\":\"built\",\"outputs\":[]}}\\n'\n",
            request_path.display()
        ),
    )
    .expect("helper writes");
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).expect("helper executable");
    let mut fixture = FrontendFixture::spawn_with_store(
        None,
        "unix:///fixed-gateway.sock",
        [
            ("TELCHAR_TEST_BUILD_HELPER", helper.display().to_string()),
            ("OTEL_EXPORTER_OTLP_ENDPOINT", collector.endpoint()),
            ("OTEL_EXPORTER_OTLP_PROTOCOL", "grpc".to_owned()),
        ],
    );
    let child = &mut fixture.frontend;
    let mut input = child.stdin.take().expect("server input");
    let mut output = child.stdout.take().expect("server output");
    complete_handshake(&mut input, &mut output);
    write_build_derivation_request(&mut input, "x86_64-linux", 0);
    input.flush().expect("BuildDerivation request flushes");

    assert_eq!(read_integer(&mut output), STDERR_ERROR);
    assert_eq!(read_string(&mut output), "Error");
    let _level = read_integer(&mut output);
    assert_eq!(read_string(&mut output), "Error");
    assert_eq!(read_string(&mut output), "BuildDerivation execution failed");
    assert_eq!(read_integer(&mut output), 0, "error has no position");
    assert_eq!(read_integer(&mut output), 0, "error has no trace");
    drop(input);
    drop(output);
    assert!(child.wait().expect("Telchar exits").success());

    let helper_request: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&request_path).expect("helper request reads"))
            .expect("helper request is JSON");
    let request_id = helper_request["request_id"]
        .as_str()
        .expect("helper request ID is a string");
    let mut database = fixture.database.connect();
    let session_id = database
        .query_one(
            "SELECT session_id FROM request_attachments WHERE request_id = $1",
            &[&request_id],
        )
        .expect("attachment reads")
        .get::<_, String>(0);
    assert_eq!(
        telchar::persistence::read_request_attachment(
            fixture.database.url(),
            &session_id,
            request_id
        )
        .expect("attachment reads")
        .expect("attachment exists")
        .state,
        telchar::persistence::RequestAttachmentState::Detached
    );
    assert_released_derivation_lease(&fixture.database, request_id);
    assert_eq!(
        database
            .query_one(
                "SELECT count(*) FROM store_leases WHERE owner_id = $1 AND state = 'active'",
                &[&request_id],
            )
            .expect("active lease count reads")
            .get::<_, i64>(0),
        0,
        "missing output left active request leases"
    );
    let deadline = Instant::now() + Duration::from_secs(4);
    while fixture
        .daemon
        .try_wait()
        .expect("daemon status reads")
        .is_none()
    {
        assert!(
            Instant::now() < deadline,
            "daemon telemetry shutdown timed out"
        );
        thread::sleep(Duration::from_millis(10));
    }
    collector.assert_histogram_attributes(
        "telchar.build.phase.duration",
        &[("phase", "execute"), ("outcome", "failure")],
        0.0,
    );
    let stderr = fixture.finish();
    assert!(
        stderr.contains("worker.build_derivation.failed"),
        "{stderr}"
    );
    assert!(!stderr.contains(request_id), "{stderr}");
    assert!(!stderr.contains(&session_id), "{stderr}");
    assert!(
        !stderr.contains(
            "/nix/store/11111111111111111111111111111111-telchar-build-derivation-contract"
        ),
        "{stderr}"
    );
    fs::remove_dir_all(root).expect("fixture cleans");
}

#[test]
fn invalid_output_metadata_fails_before_result_and_releases_request_state() {
    let root = std::env::temp_dir().join(format!(
        "telchar-operation-invalid-output-metadata-{}-{}",
        std::process::id(),
        FIXTURE_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir(&root).expect("fixture root creates");
    let build_helper = root.join("build-helper");
    fs::write(
        &build_helper,
        "#!/bin/sh\nset -eu\ncat >/dev/null\nprintf '{\"version\":1,\"success\":true,\"status\":\"built\",\"outputs\":[[\"out\",\"/nix/store/11111111111111111111111111111111-telchar-build-derivation-contract\"]]}\\n'\n",
    )
    .expect("build helper writes");
    fs::set_permissions(&build_helper, fs::Permissions::from_mode(0o700))
        .expect("build helper executable");
    let nar_path = root.join("output.nar");
    fs::write(&nar_path, regular_nar(b"telchar-output-metadata-secret"))
        .expect("output NAR writes");
    let export_helper = root.join("export-helper");
    fs::write(
        &export_helper,
        format!(
            "#!/bin/sh\nset -eu\ncat >/dev/null\ncat '{}'\n",
            nar_path.display()
        ),
    )
    .expect("export helper writes");
    fs::set_permissions(&export_helper, fs::Permissions::from_mode(0o700))
        .expect("export helper executable");
    let nix = root.join("nix");
    fs::write(
        &nix,
        "#!/bin/sh\nset -eu\nprintf '{\"/nix/store/00000000000000000000000000000000-telchar-build-derivation-contract.drv\":{\"narHash\":\"sha256-bCvi8SoWhgXry6N4IobDjq8/XXh7eouySlQNImf/aOE=\",\"narSize\":136,\"signatures\":[],\"references\":[],\"deriver\":null,\"ca\":null},\"/nix/store/11111111111111111111111111111111-telchar-build-derivation-contract\":{\"narHash\":\"sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=\",\"narSize\":136,\"signatures\":[],\"references\":[],\"deriver\":null,\"ca\":null}}\\n'\n",
    )
    .expect("Nix query helper writes");
    fs::set_permissions(&nix, fs::Permissions::from_mode(0o700)).expect("Nix helper executable");
    let mut fixture = FrontendFixture::spawn_with_store(
        None,
        "unix:///fixed-gateway.sock",
        [
            (
                "TELCHAR_TEST_BUILD_HELPER",
                build_helper.display().to_string(),
            ),
            (
                "TELCHAR_TEST_EXPORT_HELPER",
                export_helper.display().to_string(),
            ),
            ("TELCHAR_NIX", nix.display().to_string()),
        ],
    );
    let child = &mut fixture.frontend;
    let mut input = child.stdin.take().expect("server input");
    let mut output = child.stdout.take().expect("server output");
    complete_handshake(&mut input, &mut output);
    write_build_derivation_request(&mut input, "x86_64-linux", 0);
    input.flush().expect("BuildDerivation request flushes");

    assert_eq!(read_integer(&mut output), STDERR_ERROR);
    assert_eq!(read_string(&mut output), "Error");
    let _level = read_integer(&mut output);
    assert_eq!(read_string(&mut output), "Error");
    assert_eq!(read_string(&mut output), "BuildDerivation execution failed");
    assert_eq!(read_integer(&mut output), 0, "error has no position");
    assert_eq!(read_integer(&mut output), 0, "error has no trace");
    drop(input);
    drop(output);
    assert!(child.wait().expect("Telchar exits").success());

    let mut database = fixture.database.connect();
    let request_id = request_id(&mut database);
    let session_id = database
        .query_one(
            "SELECT session_id FROM request_attachments WHERE request_id = $1",
            &[&request_id],
        )
        .expect("attachment reads")
        .get::<_, String>(0);
    assert_eq!(
        telchar::persistence::read_request_attachment(
            fixture.database.url(),
            &session_id,
            &request_id
        )
        .expect("attachment reads")
        .expect("attachment exists")
        .state,
        telchar::persistence::RequestAttachmentState::Detached
    );
    assert_released_derivation_lease(&fixture.database, &request_id);
    assert_eq!(
        database
            .query_one(
                "SELECT count(*) FROM store_leases WHERE owner_id = $1 AND state = 'active'",
                &[&request_id],
            )
            .expect("active lease count reads")
            .get::<_, i64>(0),
        0,
        "invalid output metadata left active request leases"
    );
    let stderr = fixture.finish();
    assert!(
        stderr.contains("worker.build_derivation.output_validation_failed"),
        "{stderr}"
    );
    assert!(!stderr.contains(&request_id), "{stderr}");
    assert!(!stderr.contains(&session_id), "{stderr}");
    assert!(
        !stderr.contains("telchar-output-metadata-secret"),
        "{stderr}"
    );
    assert!(
        !stderr.contains(
            "/nix/store/11111111111111111111111111111111-telchar-build-derivation-contract"
        ),
        "{stderr}"
    );
    fs::remove_dir_all(root).expect("fixture cleans");
}

#[test]
fn output_hook_gates_owned_success_followers_and_publication_once() {
    let root = tempfile::tempdir().unwrap();
    let helper = root.path().join("build");
    let hook = root.path().join("hook");
    let publisher = root.path().join("publish");
    let entered = root.path().join("entered");
    let released = root.path().join("released");
    let published = root.path().join("published");
    let config = root.path().join("config.toml");
    fs::write(&helper, "#!/bin/sh\ncat >/dev/null\nprintf '{\"version\":1,\"success\":true,\"status\":\"built\",\"outputs\":[[\"out\",\"/nix/store/11111111111111111111111111111111-telchar-build-derivation-contract\"]]}\\n'\n").unwrap();
    fs::write(
        &hook,
        format!(
            "#!/bin/sh\ncat >> '{}'\nwhile [ ! -e '{}' ]; do sleep 0.01; done\n",
            entered.display(),
            released.display()
        ),
    )
    .unwrap();
    fs::write(
        &publisher,
        format!("#!/bin/sh\ncat >> '{}'\n", published.display()),
    )
    .unwrap();
    for path in [&helper, &hook, &publisher] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    fs::write(&config, format!("route_trivial_local = false\n[backends.local]\nname = \"local\"\nsystem = \"x86_64-linux\"\nmaximum_concurrent_builds = 1\n[output_hook]\nexecutable = \"{}\"\ntimeout_seconds = 20\n[post_build_hook]\nexecutable = \"{}\"\n", hook.display(), publisher.display())).unwrap();
    let mut fixture = FrontendFixture::spawn_multi_with_store(
        "unix:///fixed-gateway.sock",
        [
            ("TELCHAR_CONFIG", config.display().to_string()),
            ("TELCHAR_TEST_BUILD_HELPER", helper.display().to_string()),
        ],
    );
    let mut input = fixture.frontend.stdin.take().unwrap();
    let mut output = fixture.frontend.stdout.take().unwrap();
    complete_handshake(&mut input, &mut output);
    write_build_derivation_request(&mut input, "x86_64-linux", 0);
    input.flush().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !entered.exists() {
        assert!(Instant::now() < deadline, "output hook did not start");
        thread::sleep(Duration::from_millis(10));
    }
    let mut follower = Command::new(env!("CARGO_BIN_EXE_telchar"))
        .arg("serve-stdio")
        .env("TELCHAR_CONFIG", fixture.root.join("telchar.toml"))
        .env("TELCHAR_IPC_SOCKET", fixture.root.join("daemon.sock"))
        .env("TELCHAR_AUTHENTICATED_KEY", "SHA256:fixture")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut follower_input = follower.stdin.take().unwrap();
    let mut follower_output = follower.stdout.take().unwrap();
    complete_handshake(&mut follower_input, &mut follower_output);
    write_build_derivation_request(&mut follower_input, "x86_64-linux", 0);
    follower_input.flush().unwrap();
    assert_eq!(
        read_integer(&mut follower_output),
        nix_worker_protocol::STDERR_NEXT
    );
    assert_eq!(
        read_string(&mut follower_output),
        "identical build already in progress\n"
    );
    let mut database = fixture.database.connect();
    assert_eq!(
        database
            .query_one("SELECT state FROM shared_builds", &[])
            .unwrap()
            .get::<_, String>(0),
        "collecting"
    );
    assert_eq!(
        database
            .query_one("SELECT count(*) FROM post_build_hooks_outbox", &[])
            .unwrap()
            .get::<_, i64>(0),
        0
    );
    assert!(!published.exists());
    let (leader_tx, leader_rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let frame = read_integer(&mut output);
        leader_tx.send((frame, output)).unwrap();
    });
    let (follower_tx, follower_rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let frame = read_integer(&mut follower_output);
        follower_tx.send((frame, follower_output)).unwrap();
    });
    assert!(leader_rx.recv_timeout(Duration::from_millis(100)).is_err());
    assert!(
        follower_rx
            .recv_timeout(Duration::from_millis(100))
            .is_err()
    );
    fs::write(&released, b"release").unwrap();
    let mut streams = Vec::new();
    for (frame, mut stream) in [
        leader_rx.recv_timeout(Duration::from_secs(10)).unwrap(),
        follower_rx.recv_timeout(Duration::from_secs(10)).unwrap(),
    ] {
        assert_eq!(frame, STDERR_LAST);
        assert_eq!(read_integer(&mut stream), 0);
        assert_eq!(read_string(&mut stream), "");
        for _ in 0..6 {
            read_integer(&mut stream);
        }
        for _ in 0..read_integer(&mut stream) {
            read_string(&mut stream);
            read_string(&mut stream);
        }
        streams.push(stream);
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    while fs::read(&published).unwrap_or_default().is_empty() {
        assert!(Instant::now() < deadline, "publisher did not run");
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        fs::read_to_string(&entered).unwrap(),
        "[\"/nix/store/11111111111111111111111111111111-telchar-build-derivation-contract\"]\n"
    );
    assert_eq!(fs::read_to_string(&published).unwrap().lines().count(), 1);
    assert_eq!(
        database
            .query_one("SELECT state FROM shared_builds", &[])
            .unwrap()
            .get::<_, String>(0),
        "succeeded"
    );
    drop(input);
    drop(follower_input);
    drop(streams);
    assert!(fixture.frontend.wait().unwrap().success());
    assert!(follower.wait().unwrap().success());
    fixture.finish();
}

#[test]
fn output_hook_nonzero_and_timeout_fail_before_durable_success_or_publication() {
    for command in ["exit 7", "while :; do :; done"] {
        let root = tempfile::tempdir().unwrap();
        let helper = root.path().join("build");
        let hook = root.path().join("hook");
        let config = root.path().join("config.toml");
        fs::write(&helper, "#!/bin/sh\ncat >/dev/null\nprintf '{\"version\":1,\"success\":true,\"status\":\"built\",\"outputs\":[[\"out\",\"/nix/store/11111111111111111111111111111111-telchar-build-derivation-contract\"]]}\\n'\n").unwrap();
        fs::write(&hook, format!("#!/bin/sh\ncat >/dev/null\n{command}\n")).unwrap();
        for path in [&helper, &hook] {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        fs::write(&config, format!("route_trivial_local = false\n[backends.local]\nname = \"local\"\nsystem = \"x86_64-linux\"\nmaximum_concurrent_builds = 1\n[output_hook]\nexecutable = \"{}\"\ntimeout_seconds = 1\n[post_build_hook]\nexecutable = \"/bin/false\"\n", hook.display())).unwrap();
        let mut fixture = FrontendFixture::spawn_with_store(
            None,
            "unix:///fixed-gateway.sock",
            [
                ("TELCHAR_CONFIG", config.display().to_string()),
                ("TELCHAR_TEST_BUILD_HELPER", helper.display().to_string()),
            ],
        );
        let mut input = fixture.frontend.stdin.take().unwrap();
        let mut output = fixture.frontend.stdout.take().unwrap();
        complete_handshake(&mut input, &mut output);
        write_build_derivation_request(&mut input, "x86_64-linux", 0);
        input.flush().unwrap();
        assert_eq!(read_integer(&mut output), STDERR_LAST);
        assert_eq!(read_integer(&mut output), 9);
        assert_eq!(read_string(&mut output), "output hook command failed");
        for _ in 0..6 {
            read_integer(&mut output);
        }
        assert_eq!(read_integer(&mut output), 0);
        let mut database = fixture.database.connect();
        assert_eq!(
            database
                .query_one("SELECT state FROM shared_builds", &[])
                .unwrap()
                .get::<_, String>(0),
            "failed"
        );
        assert_eq!(
            database
                .query_one("SELECT count(*) FROM post_build_hooks_outbox", &[])
                .unwrap()
                .get::<_, i64>(0),
            0
        );
        assert_eq!(database.query_one("SELECT count(*) FROM store_leases WHERE purpose = 'output' AND state = 'active'", &[]).unwrap().get::<_, i64>(0), 0);
        drop(input);
        drop(output);
        assert!(fixture.frontend.wait().unwrap().success());
        fixture.finish();
    }
}
