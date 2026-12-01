//! Byte-exact original derivation storage and existing node-history lifecycle.
use std::time::Duration;
use telchar::backend::BackendKind;
use telchar_test_support::postgres::PostgresFixture;

#[test]
fn postgres_supports_real_lz4_toast_before_original_migration() {
    let db = PostgresFixture::start();
    let mut client = db.connect();
    client.batch_execute("CREATE TEMP TABLE lz4_probe (original bytea COMPRESSION lz4); ALTER TABLE lz4_probe ALTER COLUMN original SET STORAGE EXTENDED").unwrap();
    let bytes = b"exact original bytes\0\xff".repeat(5000);
    client
        .execute("INSERT INTO lz4_probe VALUES ($1)", &[&bytes])
        .unwrap();
    let row = client.query_one("SELECT original, pg_column_compression(original), pg_column_size(original) FROM lz4_probe", &[]).unwrap();
    assert_eq!(row.get::<_, Vec<u8>>(0), bytes);
    assert_eq!(row.get::<_, String>(1), "lz4");
    assert!((row.get::<_, i32>(2) as usize) < bytes.len());
}

#[test]
fn originals_are_optional_write_once_exact_and_archived_before_node_discard() {
    let mut db = PostgresFixture::start();
    telchar::persistence::migrate(db.url()).unwrap();
    let path = "/nix/store/11111111111111111111111111111111-original.drv";
    telchar::persistence::claim_shared_build(
        db.url(),
        path,
        &[1; 32],
        "local",
        BackendKind::Local,
        BackendKind::Local.capabilities(),
        None,
        &["/nix/store/22222222222222222222222222222222-output"],
    )
    .unwrap();
    let bytes = (0..16 * 1024 * 1024)
        .map(|index| b"Derive(\0\xff)"[index % 10])
        .collect::<Vec<_>>();
    telchar::persistence::retain_original_derivation(db.url(), path, &[1; 32], &bytes).unwrap();
    telchar::persistence::retain_original_derivation(
        db.url(),
        path,
        &[1; 32],
        b"must not overwrite",
    )
    .unwrap();
    db.restart();
    let row = db.connect().query_one("SELECT original_derivation, pg_column_compression(original_derivation) FROM shared_builds",&[]).unwrap();
    assert_eq!(row.get::<_, Vec<u8>>(0), bytes);
    assert_eq!(row.get::<_, String>(1), "lz4");
    telchar::persistence::start_shared_build(db.url(), path).unwrap();
    telchar::persistence::complete_shared_build_failure(
        db.url(),
        path,
        "fixture",
        &serde_json::json!({}),
        Duration::from_secs(1),
    )
    .unwrap();
    db.connect().batch_execute("UPDATE shared_builds SET created_at=now()-interval '4 days',started_at=now()-interval '4 days',completed_at=now()-interval '3 days',expires_at=now()-interval '2 days'; UPDATE shared_build_attempts SET created_at=now()-interval '4 days',started_at=now()-interval '4 days',completed_at=now()-interval '3 days'").unwrap();
    // Runtime-configured serializer limit must refuse before delivery or deletion.
    let root = tempfile::tempdir().unwrap();
    let config_path = root.path().join("config.toml");
    std::fs::write(&config_path,"route_trivial_local=false\n[history_retention]\nretention_days=1\ndiscard=true\nmaximum_snapshot_bytes=1024").unwrap();
    let config =
        telchar::service::config::ServiceConfig::load_with_environment(&config_path, |_| None)
            .unwrap();
    assert!(
        telchar::service::archive::maintain_history(
            db.url(),
            config.history_retention(),
            &mut Default::default()
        )
        .is_err()
    );
    assert!(
        telchar::persistence::read_shared_build(db.url(), path)
            .unwrap()
            .is_some()
    );
    let mut archive = None;
    assert_eq!(
        telchar::persistence::archive_terminal_history(
            db.url(),
            Duration::from_secs(86400),
            1,
            |_, payload| {
                archive = Some(serde_json::from_slice::<serde_json::Value>(payload).unwrap());
                Ok(())
            }
        )
        .unwrap(),
        1
    );
    let encoded = archive.unwrap()["build"]["original_derivation"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(encoded.len(), 32 * 1024 * 1024);
    let decoded = (0..encoded.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&encoded[i..i + 2], 16).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(decoded, bytes);
    assert!(
        telchar::persistence::read_shared_build(db.url(), path)
            .unwrap()
            .is_none()
    );
}

#[test]
fn null_capture_and_identity_replacement_preserve_write_once_fencing() {
    let db = PostgresFixture::start();
    telchar::persistence::migrate(db.url()).unwrap();
    let path = "/nix/store/33333333333333333333333333333333-identity.drv";
    let claim = |digest: &[u8]| {
        telchar::persistence::claim_shared_build(
            db.url(),
            path,
            digest,
            "local",
            BackendKind::Local,
            BackendKind::Local.capabilities(),
            None,
            &["/nix/store/22222222222222222222222222222222-output"],
        )
        .unwrap()
    };
    claim(&[1; 32]);
    assert!(
        db.connect()
            .query_one("SELECT original_derivation IS NULL FROM shared_builds", &[])
            .unwrap()
            .get::<_, bool>(0)
    );
    telchar::persistence::retain_original_derivation(db.url(), path, &[2; 32], b"foreign").unwrap();
    assert!(
        db.connect()
            .query_one("SELECT original_derivation IS NULL FROM shared_builds", &[])
            .unwrap()
            .get::<_, bool>(0)
    );
    telchar::persistence::retain_original_derivation(db.url(), path, &[1; 32], b"exact").unwrap();
    // Joining another live reference and disabling future capture never erase bytes.
    claim(&[1; 32]);
    assert_eq!(
        db.connect()
            .query_one("SELECT original_derivation FROM shared_builds", &[])
            .unwrap()
            .get::<_, Vec<u8>>(0),
        b"exact"
    );
    telchar::persistence::start_shared_build(db.url(), path).unwrap();
    telchar::persistence::complete_shared_build_failure(
        db.url(),
        path,
        "fixture",
        &serde_json::json!({}),
        Duration::from_secs(1),
    )
    .unwrap();
    claim(&[2; 32]);
    assert!(
        db.connect()
            .query_one("SELECT original_derivation IS NULL FROM shared_builds", &[])
            .unwrap()
            .get::<_, bool>(0)
    );
}

#[test]
fn configured_snapshot_limit_also_preserves_rows_without_originals() {
    let db = PostgresFixture::start();
    telchar::persistence::migrate(db.url()).unwrap();
    let path = "/nix/store/44444444444444444444444444444444-no-original.drv";
    telchar::persistence::claim_shared_build(
        db.url(),
        path,
        &[4; 32],
        "local",
        BackendKind::Local,
        BackendKind::Local.capabilities(),
        None,
        &["/nix/store/22222222222222222222222222222222-output"],
    )
    .unwrap();
    telchar::persistence::start_shared_build(db.url(), path).unwrap();
    telchar::persistence::complete_shared_build_failure(
        db.url(),
        path,
        "fixture",
        &serde_json::json!({}),
        Duration::from_secs(1),
    )
    .unwrap();
    db.connect().batch_execute("UPDATE shared_builds SET created_at=now()-interval '4 days',started_at=now()-interval '4 days',completed_at=now()-interval '3 days',expires_at=now()-interval '2 days'; UPDATE shared_build_attempts SET created_at=now()-interval '4 days',started_at=now()-interval '4 days',completed_at=now()-interval '3 days'").unwrap();
    assert!(
        telchar::persistence::sweep_terminal_history_with_limit(
            db.url(),
            Duration::from_secs(86400),
            1,
            1,
            &mut Default::default(),
            |_, _| panic!("oversized snapshot cannot deliver")
        )
        .is_err()
    );
    assert!(
        telchar::persistence::read_shared_build(db.url(), path)
            .unwrap()
            .is_some()
    );
    assert_eq!(
        telchar::persistence::sweep_terminal_history_with_limit(
            db.url(),
            Duration::from_secs(86400),
            1,
            4096,
            &mut Default::default(),
            |_, _| Ok(())
        )
        .unwrap(),
        1
    );
}

#[test]
fn live_and_detached_shared_references_preserve_original_until_existing_detail_cleanup() {
    let db = PostgresFixture::start();
    telchar::persistence::migrate(db.url()).unwrap();
    let path = "/nix/store/55555555555555555555555555555555-shared-original.drv";
    telchar::persistence::claim_shared_build(
        db.url(),
        path,
        &[5; 32],
        "local",
        BackendKind::Local,
        BackendKind::Local.capabilities(),
        None,
        &["/nix/store/22222222222222222222222222222222-output"],
    )
    .unwrap();
    telchar::persistence::retain_original_derivation(
        db.url(),
        path,
        &[5; 32],
        b"retained by shared reference",
    )
    .unwrap();
    telchar::persistence::open_protocol_session(
        db.url(),
        "session",
        &"f".repeat(64),
        "ssh-pubkey:fixture",
        "audit",
        "quota",
    )
    .unwrap();
    telchar::persistence::create_build_request(
        db.url(),
        "request",
        path,
        "x86_64-linux",
        "audit",
        "quota",
    )
    .unwrap();
    telchar::persistence::attach_request(db.url(), "session", "request").unwrap();
    telchar::persistence::start_shared_build(db.url(), path).unwrap();
    telchar::persistence::complete_shared_build_failure(
        db.url(),
        path,
        "fixture",
        &serde_json::json!({}),
        Duration::from_secs(1),
    )
    .unwrap();
    db.connect().batch_execute("UPDATE shared_builds SET created_at=now()-interval '4 days',started_at=now()-interval '4 days',completed_at=now()-interval '3 days',expires_at=now()-interval '2 days'; UPDATE shared_build_attempts SET created_at=now()-interval '4 days',started_at=now()-interval '4 days',completed_at=now()-interval '3 days'").unwrap();
    assert_eq!(
        telchar::persistence::archive_terminal_history(
            db.url(),
            Duration::from_secs(86400),
            1,
            |_, _| panic!("live reference cannot archive")
        )
        .unwrap(),
        0
    );
    assert_eq!(
        db.connect()
            .query_one("SELECT original_derivation FROM shared_builds", &[])
            .unwrap()
            .get::<_, Vec<u8>>(0),
        b"retained by shared reference"
    );
    telchar::persistence::detach_request(db.url(), "session", "request").unwrap();
    assert_eq!(
        telchar::persistence::archive_terminal_history(
            db.url(),
            Duration::from_secs(86400),
            1,
            |_, _| Ok(())
        )
        .unwrap(),
        0
    );
    assert_eq!(
        db.connect()
            .query_one("SELECT original_derivation FROM shared_builds", &[])
            .unwrap()
            .get::<_, Vec<u8>>(0),
        b"retained by shared reference"
    );
}
