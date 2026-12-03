//! Durable hook delivery retries across daemon process loss.

use super::*;

#[test]
fn hook_delivery_preparation_failure_terminalizes_collecting_build() {
    let directory = tempfile::tempdir().unwrap();
    let helper = directory.path().join("build");
    fs::write(&helper, "#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' '{\"version\":1,\"success\":true,\"status\":\"built\",\"outputs\":[[\"out\",\"/nix/store/11111111111111111111111111111111-telchar-build-derivation-contract\"]]}'\n").unwrap();
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();
    let config = directory.path().join("service.toml");
    fs::write(&config, "route_trivial_local = false\n[backends.local]\nname = \"local\"\nsystem = \"x86_64-linux\"\nmaximum_concurrent_builds = 1\n[post_build_hook]\nexecutable = \"/bin/true\"\n").unwrap();
    let mut fixture = FrontendFixture::spawn_multi_with_store(
        "unix:///fixed-gateway.sock",
        [
            ("TELCHAR_TEST_BUILD_HELPER", helper.display().to_string()),
            ("TELCHAR_CONFIG", config.display().to_string()),
        ],
    );
    fixture.database.connect().batch_execute(
        "CREATE FUNCTION reject_hook_delivery_roots() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'injected hook_delivery retention failure'; END $$;
         CREATE TRIGGER reject_hook_delivery_roots BEFORE INSERT ON post_build_hook_roots FOR EACH STATEMENT EXECUTE FUNCTION reject_hook_delivery_roots();"
    ).unwrap();
    let mut input = fixture.frontend.stdin.take().unwrap();
    let mut output = fixture.frontend.stdout.take().unwrap();
    complete_handshake(&mut input, &mut output);
    write_build_derivation_request(&mut input, "x86_64-linux", 0);
    input.flush().unwrap();
    assert_eq!(read_integer(&mut output), STDERR_ERROR);
    assert_eq!(read_string(&mut output), "Error");
    read_integer(&mut output);
    assert_eq!(read_string(&mut output), "Error");
    let diagnostic = read_string(&mut output);
    assert!(!diagnostic.is_empty());
    assert_eq!(read_integer(&mut output), 0);
    assert_eq!(read_integer(&mut output), 0);
    drop(input);
    drop(output);
    assert!(fixture.frontend.wait().unwrap().success());
    let derivation =
        "/nix/store/00000000000000000000000000000000-telchar-build-derivation-contract.drv";
    assert_eq!(
        telchar::persistence::read_shared_build(fixture.database.url(), derivation)
            .unwrap()
            .unwrap()
            .state,
        telchar::persistence::SharedBuildState::Failed
    );
    assert_eq!(
        fixture
            .database
            .connect()
            .query_one("SELECT count(*) FROM post_build_hooks_outbox", &[])
            .unwrap()
            .get::<_, i64>(0),
        0
    );
    let stderr = fixture.finish();
    assert!(stderr.contains("gateway-store-retention"), "{stderr}");
}

#[test]
fn failed_hook_delivery_resumes_after_daemon_is_killed() {
    hook_delivery_after_restart(false, false);
}

#[test]
fn disabling_hook_on_restart_releases_pending_hook_delivery() {
    hook_delivery_after_restart(true, false);
}

#[test]
fn disabled_hook_restart_waits_for_durable_root_cleanup() {
    hook_delivery_after_restart(true, true);
}

fn restart_cleanup_pending(
    database: &telchar::persistence::Database,
    disable_hook: bool,
    hook_root_paths: &[PathBuf],
) -> bool {
    telchar::persistence::post_build_hooks_backlog(database)
        .unwrap()
        .0
        != 0
        || (disable_hook
            && database
                .connection()
                .unwrap()
                .query_one("SELECT EXISTS (SELECT 1 FROM post_build_hook_roots)", &[])
                .unwrap()
                .get::<_, bool>(0))
        || (disable_hook
            && hook_root_paths
                .iter()
                .any(|path| match fs::symlink_metadata(path) {
                    Ok(_) => true,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                    Err(error) => panic!("cannot inspect hook root {path:?}: {error}"),
                }))
}

fn hook_delivery_after_restart(disable_hook: bool, gate_release: bool) {
    use telchar::{backend::BackendKind, persistence as db};
    let directory = tempfile::tempdir().unwrap();
    let attempted = directory.path().join("attempted");
    let published = directory.path().join("published");
    let hook = directory.path().join("publish");
    fs::write(&hook, format!("#!/bin/sh\nif [ ! -e '{}' ]; then cat >/dev/null; touch '{}'; exit 1; fi\ncat > '{}'\n", attempted.display(), attempted.display(), published.display())).unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o700)).unwrap();
    let config = directory.path().join("service.toml");
    fs::write(&config, format!("route_trivial_local = false\n[backends.local]\nname = \"local\"\nsystem = \"x86_64-linux\"\nmaximum_concurrent_builds = 1\n[post_build_hook]\nexecutable = \"{}\"\ntimeout_seconds = 5\ninitial_backoff_seconds = 2\n", hook.display())).unwrap();
    let mut fixture = FrontendFixture::spawn_multi_with_store(
        "unix:///fixed-gateway.sock",
        [
            ("TELCHAR_TEST_BUILD_HELPER", "/bin/false".to_owned()),
            ("TELCHAR_CONFIG", config.display().to_string()),
        ],
    );
    let database = db::Database::connect(fixture.database.url())
        .unwrap()
        .with_post_build_hooks(true);
    let drv = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-hook_delivery-restart.drv";
    let output = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-hook_delivery-restart";
    db::claim_shared_build(
        &database,
        drv,
        &[1; 32],
        "local",
        BackendKind::Local,
        BackendKind::Local.capabilities(),
        None,
        &[output],
    )
    .unwrap();
    db::start_shared_build(&database, drv).unwrap();
    db::collect_shared_build(&database, drv).unwrap();
    let mut hook_root_paths = Vec::new();
    for root in db::prepare_post_build_hook_roots(&database, drv).unwrap() {
        let path = fixture.root.join("gc-roots").join(root.lease_id());
        std::os::unix::fs::symlink(&root.store_path, &path).unwrap();
        assert_eq!(fs::read_link(&path).unwrap().to_str().unwrap(), output);
        hook_root_paths.push(path);
        db::retain_post_build_hook_root(&database, &root).unwrap();
    }
    assert!(!hook_root_paths.is_empty());
    db::complete_shared_build_success(
        &database,
        drv,
        &serde_json::json!({"status":"built"}),
        Duration::from_secs(60),
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let failed: bool = fixture
            .database
            .connect()
            .query_one(
                "SELECT last_failure_class IS NOT NULL FROM post_build_hooks_outbox",
                &[],
            )
            .unwrap()
            .get(0);
        if failed {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "hook delivery failure was not persisted"
        );
        thread::sleep(Duration::from_millis(10));
    }
    fixture.daemon.kill().unwrap();
    fixture.daemon.wait().unwrap();
    let failure_log = fs::read_to_string(fixture.root.join("daemon.stderr")).unwrap();
    assert!(
        failure_log.contains("post_build_hooks.attempt_failed"),
        "{failure_log}"
    );
    assert!(!failure_log.contains("ERROR"), "{failure_log}");
    fixture.frontend.kill().unwrap();
    fixture.frontend.wait().unwrap();
    fixture.database.expire_singleton_ownership("daemon");
    if disable_hook {
        fs::write(&config, "route_trivial_local = false\n[backends.local]\nname = \"local\"\nsystem = \"x86_64-linux\"\nmaximum_concurrent_builds = 1\n").unwrap();
    }
    // Hold a representative directory-validation probe across cleanup so the
    // assertion cannot mistake unrelated transient files for owned hook roots.
    let validation_probe = disable_hook.then(|| {
        tempfile::Builder::new()
            .prefix(".telchar-retention-probe-")
            .tempfile_in(fixture.root.join("gc-roots"))
            .unwrap()
    });
    // Hold the durable row while startup removes its symlink. Filesystem absence
    // and a terminal outbox do not yet mean release/pruning has committed.
    let mut gate_client = fixture.database.connect();
    let mut release_gate = gate_release.then(|| gate_client.transaction().unwrap());
    let gate_pid: i32 = if let Some(transaction) = release_gate.as_mut() {
        transaction
            .query("SELECT * FROM post_build_hook_roots FOR UPDATE", &[])
            .unwrap();
        transaction
            .query_one("SELECT pg_backend_pid()", &[])
            .unwrap()
            .get(0)
    } else {
        0
    };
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
        .env("TELCHAR_GATEWAY_STORE_URI", "unix:///fixed-gateway.sock")
        .env(
            "TELCHAR_GATEWAY_GC_ROOT_DIRECTORY",
            fixture.root.join("gc-roots"),
        )
        .env("TELCHAR_TEST_STORE_RETENTION", "filesystem-only")
        .env("TELCHAR_TEST_BUILD_HELPER", "/bin/false")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(fs::File::create(fixture.root.join("daemon.stderr")).unwrap())
        .spawn()
        .unwrap();
    let pending_during_release = release_gate.take().map(|transaction| {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut observer = fixture.database.connect();
        loop {
            let blocked: bool = observer.query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid)))",
                &[&gate_pid],
            ).unwrap().get(0);
            if blocked { break; }
            assert!(Instant::now() < deadline, "daemon did not reach gated root release");
            thread::yield_now();
        }
        let snapshot: String = observer.query_one(
            "SELECT json_build_object('roots', (SELECT json_agg(row_to_json(r)) FROM post_build_hook_roots r),
              'outbox', (SELECT json_agg(row_to_json(o)) FROM post_build_hooks_outbox o))::text", &[],
        ).unwrap().get(0);
        assert!(hook_root_paths.iter().all(|path| fs::symlink_metadata(path)
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)));
        assert!(observer.query_one(
            "SELECT r.retained AND r.released_at IS NULL AND p.state = 'abandoned'
             FROM post_build_hook_roots r JOIN post_build_hooks_outbox p USING (attempt_id)
             WHERE r.store_path = $1", &[&output],
        ).unwrap().get::<_, bool>(0));
        let pending = restart_cleanup_pending(&database, disable_hook, &hook_root_paths);
        eprintln!("gated_cleanup pending={pending} owned_symlinks_present={} snapshot={snapshot}",
            hook_root_paths.iter().any(|path| fs::symlink_metadata(path).is_ok()));
        transaction.rollback().unwrap();
        pending
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    while restart_cleanup_pending(&database, disable_hook, &hook_root_paths) {
        assert!(
            fixture.daemon.try_wait().unwrap().is_none(),
            "{}",
            fs::read_to_string(fixture.root.join("daemon.stderr")).unwrap()
        );
        if Instant::now() >= deadline {
            let mut client = fixture.database.connect();
            let snapshot: String = client
                .query_one(
                    "SELECT json_build_object(
                         'database_time', clock_timestamp(),
                         'outbox', (SELECT json_agg(json_build_object(
                             'state', state, 'attempt_count', attempt_count,
                             'next_attempt_at', next_attempt_at,
                             'claim_expires_at', claim_expires_at,
                             'last_failure_class', last_failure_class,
                             'roots_released_at', roots_released_at
                         )) FROM post_build_hooks_outbox),
                         'roots', (SELECT json_agg(row_to_json(r)) FROM post_build_hook_roots r),
                         'ownership', (SELECT json_agg(json_build_object(
                             'kind', owner_kind, 'generation', generation,
                             'expires', lease_expires_at
                         )) FROM singleton_ownership)
                     )::text",
                    &[],
                )
                .unwrap()
                .get(0);
            let roots = fs::read_dir(fixture.root.join("gc-roots"))
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<Vec<_>>();
            panic!(
                "hook delivery did not resume: {snapshot}; filesystem roots={roots:?}; stderr={}",
                fs::read_to_string(fixture.root.join("daemon.stderr")).unwrap()
            );
        }
        thread::sleep(Duration::from_millis(10));
    }
    if disable_hook {
        assert!(!published.exists());
        assert_eq!(
            fixture
                .database
                .connect()
                .query_one("SELECT count(*) FROM post_build_hook_roots", &[])
                .unwrap()
                .get::<_, i64>(0),
            0
        );
        assert!(validation_probe.as_ref().unwrap().path().is_file());
    } else {
        let outputs: Vec<String> = serde_json::from_slice(&fs::read(published).unwrap()).unwrap();
        assert_eq!(outputs, [output]);
    }
    assert_eq!(
        db::read_shared_build(&database, drv)
            .unwrap()
            .unwrap()
            .state,
        db::SharedBuildState::Succeeded
    );
    let stderr = fixture.finish();
    assert!(!stderr.contains("ERROR"), "{stderr}");
    if let Some(pending) = pending_during_release {
        assert!(
            pending,
            "restart completion must include durable root cleanup, not only unlink"
        );
    }
}
