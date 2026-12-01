//! Focused validation contracts.

use super::*;

#[test]
fn promotes_matching_staged_nar_and_verifies_registered_metadata() {
    let staging = TestDirectory::create();
    let declared = declared_path_info();
    let mut backend = RecordingBackend::accepting(registered_path_info());

    let registered = validate_and_promote_nar(
        Cursor::new(regular_nar(CONTENT)),
        staging.path(),
        Path::new(STORE_DIRECTORY),
        &declared,
        &mut backend,
    )
    .expect("matching NAR promotes");

    assert_eq!(registered, registered_path_info());
    let request = backend.request.expect("helper invoked once");
    assert_eq!(request.version, 1);
    assert_eq!(request.store_uri, "unix:///run/nix-daemon.sock");
    assert_eq!(request.staging_directory, staging.path());
    assert_eq!(request.path, declared.path);
    assert_eq!(request.nar_hash_hex, hex_hash(NAR_HASH));
    assert_eq!(request.nar_size, declared.nar_size);
    assert!(request.nar_path.starts_with(staging.path()));
    assert!(
        !request.nar_path.exists(),
        "staging file leaked after success"
    );
    assert_eq!(
        backend.queried_paths,
        vec![declared.references[0].clone(), declared.path]
    );
    assert_directory_empty(staging.path());
}

#[test]
fn promotion_debug_diagnostics_explain_hash_rejection_without_private_metadata() {
    use std::io::Write;
    use std::sync::{Arc, Mutex};
    #[derive(Clone, Default)]
    struct Logs(Arc<Mutex<Vec<u8>>>);
    impl Write for Logs {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    const NAME: &str =
        "validation::promotion_debug_diagnostics_explain_hash_rejection_without_private_metadata";
    const DEBUG: &str = "TELCHAR_PROMOTION_DEBUG_TEST";
    if !telchar_test_support::process::is_child(NAME) {
        for debug in [false, true] {
            telchar_test_support::process::assert_success(
                telchar_test_support::process::command(NAME).env(DEBUG, debug.to_string()),
            );
        }
        return;
    }
    let debug = std::env::var(DEBUG).unwrap() == "true";
    let logs = Logs::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(if debug {
            tracing::Level::DEBUG
        } else {
            tracing::Level::INFO
        })
        .without_time()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    tracing::subscriber::set_global_default(subscriber).unwrap();
    {
        let staging = TestDirectory::create();
        let mut declared = declared_path_info();
        declared.signatures = vec!["private-signature-sentinel".into()];
        let mut backend = RecordingBackend::accepting(registered_path_info());
        validate_and_promote_nar(
            Cursor::new(regular_nar(CONTENT)),
            staging.path(),
            Path::new(STORE_DIRECTORY),
            &declared,
            &mut backend,
        )
        .unwrap();
        let mut nar = regular_nar(CONTENT);
        nar[96] ^= 0xff;
        assert!(
            validate_and_promote_nar(
                Cursor::new(nar),
                staging.path(),
                Path::new(STORE_DIRECTORY),
                &declared,
                &mut backend
            )
            .is_err()
        );
    }
    let logs = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    for marker in [
        "store.promotion.started",
        "store.promotion.completed",
        "nar-hash-mismatch",
        "success=true",
        "success=false",
    ] {
        assert_eq!(logs.contains(marker), debug, "{marker}: {logs}");
    }
    assert!(!logs.contains("private-signature-sentinel"), "{logs}");
    assert!(
        !logs.contains(CONTENT.escape_ascii().to_string().as_str()),
        "{logs}"
    );
}

#[test]
fn rejects_nar_above_transfer_limit_before_helper_invocation() {
    let staging = TestDirectory::create();
    let declared = declared_path_info();
    let mut backend = RecordingBackend::accepting(registered_path_info());
    let mut session = TransferBudget::new(1_000);
    let mut source = LimitedReader::new(Cursor::new(regular_nar(CONTENT)), 135, &mut session);

    let error = validate_and_promote_nar(
        &mut source,
        staging.path(),
        Path::new(STORE_DIRECTORY),
        &declared,
        &mut backend,
    )
    .expect_err("NAR above object limit must fail before promotion");

    assert!(error.to_string().contains("NAR object byte limit exceeded"));
    assert_eq!(session.charged(), 135);
    assert!(
        backend.request.is_none(),
        "helper invoked for transfer-limit rejection"
    );
    assert!(backend.queried_paths.is_empty());
    assert_directory_empty(staging.path());
}

#[test]
fn rejects_content_hash_mismatch_before_helper_invocation() {
    let staging = TestDirectory::create();
    let mut nar = regular_nar(CONTENT);
    nar[96] ^= 0xff;
    let declared = declared_path_info();
    let mut backend = RecordingBackend::accepting(registered_path_info());

    let error = validate_and_promote_nar(
        Cursor::new(nar),
        staging.path(),
        Path::new(STORE_DIRECTORY),
        &declared,
        &mut backend,
    )
    .expect_err("mutated content must fail");

    assert!(error.to_string().contains("NAR hash mismatch"));
    assert!(
        backend.request.is_none(),
        "helper invoked for hash mismatch"
    );
    assert_eq!(backend.queried_paths, vec![declared.path]);
    assert_directory_empty(staging.path());
}

#[test]
fn rejects_declared_size_mismatch_before_helper_invocation() {
    let staging = TestDirectory::create();
    let mut declared = declared_path_info();
    declared.nar_size += 1;
    let mut backend = RecordingBackend::accepting(registered_path_info());

    let error = validate_and_promote_nar(
        Cursor::new(regular_nar(CONTENT)),
        staging.path(),
        Path::new(STORE_DIRECTORY),
        &declared,
        &mut backend,
    )
    .expect_err("size mismatch must fail");

    assert!(error.to_string().contains("NAR size mismatch"));
    assert!(
        backend.request.is_none(),
        "helper invoked for size mismatch"
    );
    assert_eq!(backend.queried_paths, vec![declared.path]);
    assert_directory_empty(staging.path());
}

#[test]
fn preserves_fixed_output_content_address_during_promotion() {
    let staging = TestDirectory::create();
    let mut declared = declared_path_info();
    declared.content_address =
        Some("fixed:r:sha256:0000000000000000000000000000000000000000000000000000".into());
    let mut registered = registered_path_info();
    registered.content_address = declared.content_address.clone();
    let mut backend = RecordingBackend::accepting(registered.clone());

    let result = validate_and_promote_nar(
        Cursor::new(regular_nar(CONTENT)),
        staging.path(),
        Path::new(STORE_DIRECTORY),
        &declared,
        &mut backend,
    )
    .expect("fixed-output metadata promotes");

    assert_eq!(result.content_address, registered.content_address);
    assert_eq!(
        backend
            .request
            .as_ref()
            .expect("promotion invoked")
            .content_address,
        declared.content_address
    );
}

#[test]
fn preserves_signatures_during_promotion() {
    let staging = TestDirectory::create();
    let mut declared = declared_path_info();
    declared.signatures = vec!["cache.nixos.org-1:fixture".into()];
    let mut backend = RecordingBackend::accepting(registered_path_info());

    validate_and_promote_nar(
        Cursor::new(regular_nar(CONTENT)),
        staging.path(),
        Path::new(STORE_DIRECTORY),
        &declared,
        &mut backend,
    )
    .expect("signed path promotes");

    assert_eq!(
        backend.request.expect("promotion invoked").signatures,
        declared.signatures
    );
}

#[test]
fn ignores_imported_ultimate_metadata() {
    let staging = TestDirectory::create();
    let mut declared = declared_path_info();
    declared.ultimate = true;
    let mut backend = RecordingBackend::accepting(registered_path_info());

    validate_and_promote_nar(
        Cursor::new(regular_nar(CONTENT)),
        staging.path(),
        Path::new(STORE_DIRECTORY),
        &declared,
        &mut backend,
    )
    .expect("ultimate metadata is local trust and does not prevent import");

    assert!(backend.request.is_some(), "promotion was not invoked");
    assert_directory_empty(staging.path());
}

#[test]
fn accepts_derivation_store_path_as_imported_object() {
    let staging = TestDirectory::create();
    let mut declared = declared_path_info();
    declared.path = PathBuf::from("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-imported.drv");
    let mut registered = registered_path_info();
    registered.path = declared.path.clone();
    let mut backend = RecordingBackend::accepting(registered.clone());

    let result = validate_and_promote_nar(
        Cursor::new(regular_nar(CONTENT)),
        staging.path(),
        Path::new(STORE_DIRECTORY),
        &declared,
        &mut backend,
    )
    .expect("derivation store path promotes");

    assert_eq!(result, registered);
}

#[test]
fn accepts_derivation_store_path_as_reference() {
    let staging = TestDirectory::create();
    let mut declared = declared_path_info();
    declared.references = vec![PathBuf::from(
        "/nix/store/11111111111111111111111111111111-input.drv",
    )];
    let mut registered = registered_path_info();
    registered.references = declared.references.clone();
    let mut backend = RecordingBackend::accepting(registered.clone());

    let result = validate_and_promote_nar(
        Cursor::new(regular_nar(CONTENT)),
        staging.path(),
        Path::new(STORE_DIRECTORY),
        &declared,
        &mut backend,
    )
    .expect("derivation reference promotes");

    assert_eq!(result, registered);
}

#[test]
fn rejects_invalid_and_duplicate_path_metadata_before_staging() {
    let cases: Vec<(&str, DeclarationMutation)> = vec![
        (
            "path outside store",
            Box::new(|info| info.path = PathBuf::from("/tmp/not-store")),
        ),
        (
            "short path basename",
            Box::new(|info| info.path = PathBuf::from("/nix/store/short")),
        ),
        (
            "invalid path hash",
            Box::new(|info| {
                info.path = PathBuf::from("/nix/store/eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee-bad")
            }),
        ),
        (
            "missing path separator",
            Box::new(|info| {
                info.path = PathBuf::from("/nix/store/0123456789abcdfghijklmnpqrsvwxyztelchar")
            }),
        ),
        (
            "illegal path name",
            Box::new(|info| {
                info.path =
                    PathBuf::from("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-name@invalid")
            }),
        ),
        (
            "reserved path name",
            Box::new(|info| {
                info.path = PathBuf::from("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-.")
            }),
        ),
        (
            "overlong path",
            Box::new(|info| {
                info.path = Path::new(STORE_DIRECTORY).join(format!(
                    "0123456789abcdfghijklmnpqrsvwxyz-{}",
                    "a".repeat(179)
                ))
            }),
        ),
        (
            "invalid reference",
            Box::new(|info| info.references.push(PathBuf::from("relative"))),
        ),
        (
            "duplicate reference",
            Box::new(|info| info.references.push(info.references[0].clone())),
        ),
        (
            "invalid deriver",
            Box::new(|info| info.deriver = Some(PathBuf::from(PATH))),
        ),
    ];

    for (label, mutate) in cases {
        let staging = TestDirectory::create();
        let mut declared = declared_path_info();
        mutate(&mut declared);
        let mut backend = RecordingBackend::accepting(registered_path_info());

        let error = validate_and_promote_nar(
            Cursor::new(regular_nar(CONTENT)),
            staging.path(),
            Path::new(STORE_DIRECTORY),
            &declared,
            &mut backend,
        )
        .unwrap_err();

        assert!(error.to_string().contains("invalid"), "{label}: {error}");
        assert!(backend.request.is_none(), "{label} invoked helper");
        assert!(backend.queried_paths.is_empty(), "{label} queried store");
        assert_directory_empty(staging.path());
    }
}

#[test]
fn rejects_reference_count_above_limit_before_staging() {
    let staging = TestDirectory::create();
    let mut declared = declared_path_info();
    declared.references = (0..=MAXIMUM_PROMOTION_REFERENCES)
        .map(|index| {
            Path::new(STORE_DIRECTORY)
                .join(format!("{:032}-reference-{index}", format!("{index:x}")))
        })
        .collect();
    let mut backend = RecordingBackend::accepting(registered_path_info());

    let error = validate_and_promote_nar(
        Cursor::new(regular_nar(CONTENT)),
        staging.path(),
        Path::new(STORE_DIRECTORY),
        &declared,
        &mut backend,
    )
    .expect_err("excess references must fail");

    assert!(error.to_string().contains("too many references"));
    assert!(backend.request.is_none());
    assert!(backend.queried_paths.is_empty());
    assert_directory_empty(staging.path());
}

#[test]
fn rejects_missing_reference_before_staging() {
    let staging = TestDirectory::create();
    let declared = declared_path_info();
    let mut backend = RecordingBackend::accepting(registered_path_info());
    backend.valid_paths = vec![false];

    let error = validate_and_promote_nar(
        Cursor::new(regular_nar(CONTENT)),
        staging.path(),
        Path::new(STORE_DIRECTORY),
        &declared,
        &mut backend,
    )
    .expect_err("missing reference must fail");

    assert!(error.to_string().contains("reference is not valid"));
    assert!(backend.request.is_none());
    assert_directory_empty(staging.path());
}

#[test]
fn rejects_malformed_text_and_fixed_content_addresses_before_staging() {
    let cases = [
        "text:sha1:00000000000000000000000000000000".to_owned(),
        "text:r:sha256:0000000000000000000000000000000000000000000000000000".to_owned(),
        format!("text:sha256:{}", "0".repeat(51)),
        format!("text:sha256:{}", "0".repeat(53)),
        format!("text:sha256:{}e", "0".repeat(51)),
        format!("text:sha256:{}", "f".repeat(64)),
        "text:sha256:".to_owned(),
        "fixed:sha256:".to_owned(),
        format!("fixed:r:sha256:{}", "0".repeat(51)),
        format!("fixed:r:sha256:{}e", "0".repeat(51)),
        format!("fixed:r:blake3:{}", "0".repeat(52)),
        format!("git:sha256:{}", "0".repeat(52)),
    ];
    for address in cases {
        let staging = TestDirectory::create();
        let mut declared = declared_path_info();
        declared.content_address = Some(address.clone());
        let mut backend = RecordingBackend::accepting(registered_path_info());
        let error = validate_and_promote_nar(
            Cursor::new(regular_nar(CONTENT)),
            staging.path(),
            Path::new(STORE_DIRECTORY),
            &declared,
            &mut backend,
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("content address"),
            "{address}: {error}"
        );
        assert!(backend.request.is_none());
        assert!(backend.queried_paths.is_empty());
        assert_directory_empty(staging.path());
    }
}

#[test]
fn rejects_text_self_reference_before_contacting_daemon() {
    let staging = TestDirectory::create();
    let mut declared = declared_path_info();
    declared.content_address = Some(format!("text:sha256:{}", "0".repeat(52)));
    declared.references.push(declared.path.clone());
    let mut backend = RecordingBackend::accepting(registered_path_info());
    let error = validate_and_promote_nar(
        Cursor::new(regular_nar(CONTENT)),
        staging.path(),
        Path::new(STORE_DIRECTORY),
        &declared,
        &mut backend,
    )
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("text content address cannot reference itself"),
        "{error}"
    );
    assert!(backend.request.is_none());
    assert!(backend.queried_paths.is_empty());
    assert_directory_empty(staging.path());
}
