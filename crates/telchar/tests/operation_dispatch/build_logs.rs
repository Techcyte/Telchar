//! Tests bounded live log ordering before terminal build results.

use super::*;

#[test]
fn configured_log_capture_finishes_while_frontend_is_unread() {
    let root = tempfile::tempdir().unwrap();
    let logs = root.path().join("logs");
    fs::create_dir(&logs).unwrap();
    let config = root.path().join("service.toml");
    fs::write(&config, format!("route_trivial_local = false\n[log_retention]\nretention_days = 7\ndirectory = '{}'\nmaximum_bytes = 1048576\nmaximum_queue_bytes = 1048576\nmaximum_captures = 1\nmaximum_spool_bytes = 4194304\n[backends.local]\nname = 'local'\nsystem = 'x86_64-linux'\nmaximum_concurrent_builds = 1\n", logs.display())).unwrap();
    let helper = root.path().join("helper");
    fs::write(&helper, "#!/bin/sh\ncat >/dev/null\nprintf 'archived-build-output' >&2\nprintf '%s' '{\"version\":1,\"success\":true,\"status\":\"built\",\"outputs\":[[\"out\",\"/nix/store/11111111111111111111111111111111-telchar-build-derivation-contract\"]]}'\n").unwrap();
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();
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
    let deadline = Instant::now() + Duration::from_secs(5);
    let receipt = loop {
        let rows = fixture.database.connect().query("SELECT l.object_key, l.complete FROM attempt_log_archives l JOIN shared_build_attempts a USING (attempt_id) WHERE l.state = 'available'", &[]).unwrap();
        if let Some(row) = rows.first() {
            break (row.get::<_, String>(0), row.get::<_, bool>(1));
        }
        assert!(
            Instant::now() < deadline,
            "capture did not finish independently of unread client"
        );
        thread::sleep(Duration::from_millis(10));
    };
    assert!(receipt.1);
    assert_eq!(
        zstd::stream::decode_all(fs::File::open(receipt.0).unwrap()).unwrap(),
        b"archived-build-output"
    );
    read_build_success(output).unwrap();
    drop(input);
    assert!(fixture.frontend.wait().unwrap().success());
    fixture.finish();
}

#[test]
fn build_derivation_streams_helper_logs_before_success_result() {
    for level in ["info", "debug", "trace"] {
        check_build_logs(level, true);
    }
    check_build_logs("info", false);
}

fn check_build_logs(level: &str, export_available: bool) {
    let collector = collector::start_collector();
    let root = std::env::temp_dir().join(format!(
        "telchar-operation-log-helper-{}-{}",
        std::process::id(),
        FIXTURE_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir(&root).expect("fixture root creates");
    let helper = root.join("build-helper");
    let request_path = root.join("request-id");
    fs::write(
        &helper,
        format!(
            "#!/bin/sh\nset -eu\ncat > '{}'\nprintf '%16384s' '' | tr ' ' x >&2\nprintf '\\nbuild-log-line\\n' >&2\nprintf '{{\"version\":1,\"success\":true,\"status\":\"built\",\"outputs\":[[\"out\",\"/nix/store/11111111111111111111111111111111-telchar-build-derivation-contract\"]]}}\\n'\n",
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
            ("RUST_LOG", format!("info,telchar={level}")),
            (
                "OTEL_EXPORTER_OTLP_ENDPOINT",
                if export_available {
                    collector.endpoint()
                } else {
                    "http://127.0.0.1:1".to_owned()
                },
            ),
            ("OTEL_EXPORTER_OTLP_PROTOCOL", "grpc".to_owned()),
        ],
    );
    let child = &mut fixture.frontend;
    let mut input = child.stdin.take().expect("server input");
    let mut output = child.stdout.take().expect("server output");
    complete_handshake(&mut input, &mut output);

    write_build_derivation_request(&mut input, "x86_64-linux", 0);
    input.flush().expect("BuildDerivation request flushes");

    let mut build_logs = String::new();
    loop {
        let frame = read_integer(&mut output);
        if frame == STDERR_LAST {
            break;
        }
        assert_eq!(frame, nix_worker_protocol::STDERR_NEXT);
        build_logs.push_str(&read_string(&mut output));
        assert!(build_logs.len() <= 16_384 + "\nbuild-log-line\n".len());
    }
    assert_eq!(
        build_logs,
        format!("{}\nbuild-log-line\n", "x".repeat(16_384))
    );
    assert_eq!(read_integer(&mut output), 0, "Built status");
    assert_eq!(read_string(&mut output), "", "empty build error message");
    assert_eq!(read_integer(&mut output), 0, "times built");
    assert_eq!(read_integer(&mut output), 0, "not nondeterministic");
    assert_eq!(read_integer(&mut output), 0, "start time");
    assert_eq!(read_integer(&mut output), 0, "stop time");
    assert_eq!(read_integer(&mut output), 0, "no user CPU duration");
    assert_eq!(read_integer(&mut output), 0, "no system CPU duration");
    assert_eq!(read_integer(&mut output), 1, "one output realization");
    let output_id = read_string(&mut output);
    assert!(output_id.starts_with("sha256:") && output_id.ends_with("!out"));
    let realization: serde_json::Value = serde_json::from_str(&read_string(&mut output)).unwrap();
    assert_eq!(realization["id"], output_id);
    assert_eq!(
        realization["outPath"],
        "11111111111111111111111111111111-telchar-build-derivation-contract"
    );
    drop(input);
    drop(output);

    let status = child.wait().expect("Telchar exits");
    let request_id = fs::read_to_string(&request_path).expect("helper records request ID");
    let helper_request: serde_json::Value =
        serde_json::from_str(&request_id).expect("helper request is JSON");
    let request_id = helper_request["request_id"]
        .as_str()
        .expect("helper request ID is a string");
    assert!(request_id.starts_with("request-"), "{request_id}");
    assert!(request_id.len() <= telchar::service::ipc::MAX_IPC_COMPONENT_BYTES);
    let persisted = telchar::persistence::read_build_request(fixture.database.url(), request_id)
        .expect("build request reads")
        .expect("build request exists before helper result");
    assert_eq!(persisted.request_id, request_id);
    assert_eq!(
        persisted.derivation_path,
        "/nix/store/00000000000000000000000000000000-telchar-build-derivation-contract.drv"
    );
    assert_eq!(persisted.system, "x86_64-linux");
    let deadline = Instant::now() + Duration::from_secs(4);
    while fixture
        .daemon
        .try_wait()
        .expect("daemon status reads")
        .is_none()
    {
        assert!(
            Instant::now() < deadline,
            "daemon did not finish telemetry shutdown"
        );
        thread::sleep(Duration::from_millis(10));
    }
    let stderr = fixture.finish();
    assert!(status.success(), "Telchar failed with {status}: {stderr}");
    assert!(
        stderr.contains("worker.build_derivation.completed"),
        "{stderr}"
    );
    if level != "info" {
        assert!(
            stderr.contains("event=\"backend.routing.selected\"")
                && stderr.contains("event=\"backend.execution.started\"")
                && stderr.contains("event=\"backend.execution.completed\""),
            "missing backend lifecycle telemetry: {stderr}"
        );
    }
    assert!(
        stderr.contains("event=\"shared_build.coalescing.leader\"")
            && stderr.contains("event=\"shared_build.queue.enqueued\"")
            && stderr.contains("event=\"shared_build.queue.admitted\""),
        "missing shared-build scheduling telemetry: {stderr}"
    );
    if level != "info" {
        assert!(
            stderr.contains("event=\"shared_build.scheduler.admitted\""),
            "{stderr}"
        );
    }
    assert_eq!(
        stderr.contains("event=\"server.build.output\""),
        level != "info",
        "{stderr}"
    );
    assert!(
        !stderr.contains("build-log-line"),
        "build text leaked into diagnostics: {stderr}"
    );
    assert_eq!(stderr.contains("chunk_bytes="), level != "info", "{stderr}");
    if export_available {
        for phase in [
            "decode-build",
            "admission",
            "input-closure",
            "retain-inputs",
            "queue",
            "substitute",
            "execute",
            "validate-outputs",
            "retain-outputs",
            "respond",
        ] {
            collector.assert_histogram_attributes(
                "telchar.build.phase.duration",
                &[("phase", phase), ("outcome", "success")],
                0.0,
            );
        }
        collector.assert_span_parent("worker.operation", "server.phase");
        collector.assert_metric_attributes_are_bounded();
    }
    fs::remove_dir_all(root).expect("fixture cleans");
}
