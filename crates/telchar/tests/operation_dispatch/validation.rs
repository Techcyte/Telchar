//! Tests build admission and unsupported-operation rejection.

use super::*;

#[test]
fn valid_build_derivation_is_consumed_before_execution_unavailable_error() {
    let root = std::env::temp_dir().join(format!(
        "telchar-operation-unavailable-execution-{}-{}",
        std::process::id(),
        FIXTURE_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir(&root).expect("fixture root creates");
    let unavailable = root.join("build-helper");
    fs::write(&unavailable, "#!/bin/sh\nexit 1\n").expect("unavailable helper writes");
    fs::set_permissions(&unavailable, fs::Permissions::from_mode(0o700))
        .expect("unavailable helper executable");
    let mut fixture = FrontendFixture::spawn_with_store(
        None,
        "unix:///fixed-gateway.sock",
        [(
            "TELCHAR_TEST_BUILD_HELPER",
            unavailable.display().to_string(),
        )],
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
    let mut client = fixture.database.connect();
    assert_eq!(
        client
            .query_one("SELECT count(*) FROM build_requests", &[])
            .expect("request count reads")
            .get::<_, i64>(0),
        1,
        "execution failure discarded the immutable build request"
    );
    assert_eq!(
        client
            .query_one("SELECT state FROM request_attachments", &[])
            .expect("attachment state reads")
            .get::<_, String>(0),
        "detached",
        "execution failure left attachment attached"
    );
    assert_released_derivation_lease(&fixture.database, &request_id(&mut client));
    let stderr = fixture.finish();
    assert!(
        stderr.contains("worker.build_derivation.admitted"),
        "{stderr}"
    );
    assert!(
        stderr.contains("worker.build_derivation.failed"),
        "{stderr}"
    );
    assert!(!stderr.contains("printf telchar-remote-build"), "{stderr}");
}

#[test]
fn mismatched_build_derivation_system_is_rejected_before_execution() {
    let mut fixture = FrontendFixture::spawn(None);
    let child = &mut fixture.frontend;
    let mut input = child.stdin.take().expect("server input");
    let mut output = child.stdout.take().expect("server output");
    complete_handshake(&mut input, &mut output);

    write_build_derivation_request(&mut input, "aarch64-linux", 0);
    input.flush().expect("BuildDerivation request flushes");

    assert_eq!(read_integer(&mut output), STDERR_ERROR);
    assert_eq!(read_string(&mut output), "Error");
    let _level = read_integer(&mut output);
    assert_eq!(read_string(&mut output), "Error");
    assert_eq!(
        read_string(&mut output),
        "unsupported BuildDerivation request"
    );
    assert_eq!(read_integer(&mut output), 0, "error has no position");
    assert_eq!(read_integer(&mut output), 0, "error has no trace");
    drop(input);
    drop(output);

    assert!(child.wait().expect("Telchar exits").success());
    assert_eq!(
        fixture
            .database
            .connect()
            .query_one("SELECT count(*) FROM build_requests", &[])
            .expect("request count reads")
            .get::<_, i64>(0),
        0,
        "rejected system persisted a build request"
    );
    let stderr = fixture.finish();
    assert!(stderr.contains("unsupported-build-derivation"), "{stderr}");
    assert!(
        !stderr.contains("worker.build_derivation.admitted"),
        "{stderr}"
    );
}

#[test]
fn single_target_unsupported_modes_preserve_wire_rejection() {
    for operation in [9, 46] {
        for mode in [1, 2] {
            let mut fixture = FrontendFixture::spawn(None);
            let mut input = fixture.frontend.stdin.take().unwrap();
            let mut output = fixture.frontend.stdout.take().unwrap();
            complete_handshake(&mut input, &mut output);
            write_integer(&mut input, operation);
            write_integer(&mut input, 1);
            write_string(
                &mut input,
                b"/nix/store/11111111111111111111111111111111-mode.drv!out",
            );
            write_integer(&mut input, mode);
            input.flush().unwrap();
            let mut expected = Vec::new();
            write_integer(&mut expected, STDERR_ERROR);
            write_string(&mut expected, b"Error");
            write_integer(&mut expected, 0);
            write_string(&mut expected, b"Error");
            write_string(
                &mut expected,
                if operation == 9 {
                    b"unsupported BuildPaths request"
                } else {
                    b"unsupported BuildPathsWithResults request"
                },
            );
            write_integer(&mut expected, 0);
            write_integer(&mut expected, 0);
            let mut response = vec![0; expected.len()];
            output.read_exact(&mut response).unwrap();
            assert_eq!(response, expected);
            drop(input);
            drop(output);
            assert!(fixture.frontend.wait().unwrap().success());
            fixture.finish();
        }
    }
}

#[test]
fn multiple_direct_store_targets_reject_unsupported_mode() {
    direct_store_target_rejection(46);
}

#[test]
fn multiple_build_paths_targets_reject_unsupported_mode() {
    direct_store_target_rejection(9);
}

fn direct_store_target_rejection(operation: u64) {
    let mut fixture = FrontendFixture::spawn(None);
    let child = &mut fixture.frontend;
    let mut input = child.stdin.take().expect("server input");
    let mut output = child.stdout.take().expect("server output");
    complete_handshake(&mut input, &mut output);

    write_integer(&mut input, operation);
    write_integer(&mut input, 2);
    for name in ["first", "second"] {
        write_string(
            &mut input,
            format!("/nix/store/11111111111111111111111111111111-{name}.drv!out").as_bytes(),
        );
    }
    write_integer(&mut input, 1);
    input
        .flush()
        .expect("BuildPathsWithResults request flushes");

    assert_eq!(read_integer(&mut output), STDERR_ERROR);
    assert_eq!(read_string(&mut output), "Error");
    let _level = read_integer(&mut output);
    assert_eq!(read_string(&mut output), "Error");
    assert_eq!(
        read_string(&mut output),
        format!(
            "unsupported {} request",
            if operation == 9 {
                "BuildPaths"
            } else {
                "BuildPathsWithResults"
            }
        )
    );
    assert_eq!(read_integer(&mut output), 0, "error has no position");
    assert_eq!(read_integer(&mut output), 0, "error has no trace");
    drop(input);
    drop(output);
    assert!(child.wait().expect("Telchar exits").success());
    let stderr = fixture.finish();
    assert!(
        stderr.contains("unsupported-build-paths-with-results"),
        "{stderr}"
    );
    assert!(!stderr.contains("gateway.stored_build.failed"), "{stderr}");
}

#[test]
fn ensure_path_rejects_provisional_output_before_substitution() {
    let mut fixture = FrontendFixture::spawn_multi_with_store(
        "unix:///nix/var/nix/daemon-socket/socket",
        std::iter::empty::<(&str, String)>(),
    );
    let path = "/nix/store/11111111111111111111111111111111-telchar-provisional-output";
    let drv = "/nix/store/22222222222222222222222222222222-provisional.drv";
    let kind = telchar::backend::BackendKind::Local;
    telchar::persistence::claim_shared_build(
        fixture.database.url(),
        drv,
        &[1; 32],
        "local",
        kind,
        kind.capabilities(),
        None,
        &[path],
    )
    .unwrap();
    telchar::persistence::start_shared_build(fixture.database.url(), drv).unwrap();
    let parent = "/nix/store/33333333333333333333333333333333-parent.drv";
    telchar::persistence::claim_shared_build(
        fixture.database.url(),
        parent,
        &[2; 32],
        "local",
        kind,
        kind.capabilities(),
        None,
        &["/nix/store/44444444444444444444444444444444-parent"],
    )
    .unwrap();
    telchar::persistence::start_shared_build(fixture.database.url(), parent).unwrap();
    telchar::persistence::collect_shared_build(fixture.database.url(), parent).unwrap();
    let child_attempt =
        telchar::persistence::read_shared_build_attempt(fixture.database.url(), drv)
            .unwrap()
            .unwrap();
    let parent_attempt =
        telchar::persistence::read_shared_build_attempt(fixture.database.url(), parent)
            .unwrap()
            .unwrap();
    telchar::persistence::record_provisional_prerequisites(
        fixture.database.url(),
        child_attempt.attempt_id,
        &[parent_attempt.attempt_id],
    )
    .unwrap();
    telchar::persistence::collect_shared_build(fixture.database.url(), drv).unwrap();
    telchar::persistence::defer_shared_build_success(
        fixture.database.url(),
        drv,
        &serde_json::json!({"status":"built"}),
    )
    .unwrap();
    let mut input = fixture.frontend.stdin.take().unwrap();
    let mut output = fixture.frontend.stdout.take().unwrap();
    complete_handshake(&mut input, &mut output);
    write_integer(&mut input, 10);
    write_string(&mut input, path.as_bytes());
    input.flush().unwrap();
    assert_eq!(read_integer(&mut output), STDERR_ERROR);
    assert_eq!(read_string(&mut output), "Error");
    assert_eq!(read_integer(&mut output), 0);
    assert_eq!(read_string(&mut output), "Error");
    assert_eq!(
        read_string(&mut output),
        "EnsurePath output awaits prerequisite validation"
    );
    assert_eq!(read_integer(&mut output), 0);
    assert_eq!(read_integer(&mut output), 0);
    drop(input);
    drop(output);
    assert!(fixture.frontend.wait().unwrap().success());
    assert!(fixture.finish().contains("ensure-path"));
}

#[test]
fn query_missing_unknown_derivation_returns_framed_unknown_target() {
    let mut fixture = FrontendFixture::spawn_multi_with_store(
        "unix:///nix/var/nix/daemon-socket/socket",
        std::iter::empty::<(&str, String)>(),
    );
    let mut input = fixture.frontend.stdin.take().unwrap();
    let mut output = fixture.frontend.stdout.take().unwrap();
    complete_handshake(&mut input, &mut output);
    let path = "/nix/store/11111111111111111111111111111111-telchar-unknown.drv";
    write_integer(&mut input, 40);
    write_integer(&mut input, 1);
    write_string(&mut input, path.as_bytes());
    input.flush().unwrap();
    assert_eq!(read_integer(&mut output), STDERR_LAST);
    assert_eq!(read_integer(&mut output), 0);
    assert_eq!(read_integer(&mut output), 0);
    assert_eq!(read_integer(&mut output), 1);
    assert_eq!(read_string(&mut output), path);
    assert_eq!(read_integer(&mut output), 0);
    assert_eq!(read_integer(&mut output), 0);
    drop(input);
    drop(output);
    assert!(fixture.frontend.wait().unwrap().success());
    fixture.finish();
}

#[test]
fn ensure_path_missing_output_returns_substitution_error() {
    let mut fixture = FrontendFixture::spawn_multi_with_store(
        "unix:///nix/var/nix/daemon-socket/socket",
        std::iter::empty::<(&str, String)>(),
    );
    let mut input = fixture.frontend.stdin.take().unwrap();
    let mut output = fixture.frontend.stdout.take().unwrap();
    complete_handshake(&mut input, &mut output);
    write_integer(&mut input, 10);
    write_string(
        &mut input,
        b"/nix/store/11111111111111111111111111111111-telchar-missing-output",
    );
    input.flush().unwrap();
    assert_eq!(read_integer(&mut output), STDERR_ERROR);
    assert_eq!(read_string(&mut output), "Error");
    assert_eq!(read_integer(&mut output), 0);
    assert_eq!(read_string(&mut output), "Error");
    assert_eq!(read_string(&mut output), "EnsurePath substitution failed");
    assert_eq!(read_integer(&mut output), 0);
    assert_eq!(read_integer(&mut output), 0);
    drop(input);
    drop(output);
    assert!(fixture.frontend.wait().unwrap().success());
    assert!(fixture.finish().contains("ensure-path"));
}

#[test]
fn recognized_unsupported_operation_returns_a_distinct_framed_error() {
    let response = send_operation(39);
    assert_eq!(response.message, "unsupported worker operation");
    assert_eq!(response.rejection, "recognized-unsupported");
}

#[test]
fn unknown_operation_returns_a_framed_error() {
    let response = send_operation(0xffff);
    assert_eq!(response.message, "unknown worker operation");
    assert_eq!(response.rejection, "unknown-operation");
}
