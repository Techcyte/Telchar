//! Fresh signatures enrich retained and reconstructed manifests without changing admission.

use super::*;
#[path = "../../../tests/support/signed_input.rs"]
mod signed_input;

#[test]
fn retained_and_reconstructed_inputs_use_current_signatures() {
    let name = "nomad::callback_service::input_signature_tests::retained_and_reconstructed_inputs_use_current_signatures";
    let Ok(uri) = std::env::var("TELCHAR_WORKER_TEST_STORE_URI") else {
        let status = std::process::Command::new("bash")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../tests/worker-store.sh"
            ))
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .status()
            .unwrap();
        assert!(status.success());
        return;
    };
    let root = tempfile::tempdir().unwrap();
    let endpoint = GatewayStoreEndpoint::parse(&uri).unwrap();
    let input = signed_input::add_input(&endpoint, root.path());
    let output = "/nix/store/22222222222222222222222222222222-signature-output";
    let derivation = format!(
        r#"Derive([("out","{output}","","")],[],["{input}"],"x86_64-linux","/bin/sh",[],[("out","{output}")])"#
    );
    let request = crate::build::BuildRequest::from_stored_derivation(
        b"/nix/store/33333333333333333333333333333333-signature.drv",
        derivation.as_bytes(),
        &[crate::backend::BackendTarget::new(
            "nomad",
            crate::backend::BackendKind::Nomad,
            "x86_64-linux",
            [] as [&str; 0],
        )
        .unwrap()],
    )
    .unwrap();
    let mut closure = GatewayStoreClosureBackend::new(endpoint.clone());
    let retained = closure.input_closure(request.input_sources()).unwrap();
    let mut unsigned = input_manifest(&request, &mut closure, Some(&retained)).unwrap();
    refresh_input_signatures(&mut unsigned, &endpoint).unwrap();
    assert!(unsigned.paths[0].signatures.is_empty());
    let keys = signed_input::sign_input(&endpoint, root.path(), &input);
    signed_input::verify_input(&uri, &input, &keys);
    let mut unavailable = input_manifest(&request, &mut closure, Some(&retained)).unwrap();
    unavailable.paths[0].path = "/nix/store/44444444444444444444444444444444-producer-local".into();
    refresh_input_signatures(&mut unavailable, &endpoint).unwrap();
    assert!(unavailable.paths[0].signatures.is_empty());
    let mut source = GatewayStoreConnection::connect(&endpoint).unwrap();
    let mut nar = Vec::new();
    if source
        .nar_from_path(
            unavailable.paths[0].path.as_bytes(),
            unavailable.paths[0].nar_size,
            &mut nar,
        )
        .is_ok()
    {
        assert!(
            crate::store::export::validate_output_nar(
                nar.as_slice(),
                crate::store::export::parse_sha256_hex(&unavailable.paths[0].nar_hash).unwrap(),
                unavailable.paths[0].nar_size,
                None,
                None,
            )
            .is_err()
        );
    }
    let missing_endpoint =
        GatewayStoreEndpoint::parse(&format!("unix://{}/missing.sock", root.path().display()))
            .unwrap();
    assert!(refresh_input_signatures(&mut unavailable, &missing_endpoint).is_err());
    for retained in [Some(retained.as_slice()), None] {
        let mut manifest = input_manifest(&request, &mut closure, retained).unwrap();
        refresh_input_signatures(&mut manifest, &endpoint).unwrap();
        assert_eq!(manifest.paths[0].signatures.len(), 2);
        let current = GatewayStoreConnection::connect(&endpoint)
            .unwrap()
            .query_path_info(input.as_bytes())
            .unwrap()
            .unwrap();
        assert_eq!(
            manifest.paths[0]
                .signatures
                .iter()
                .map(|s| s.as_bytes().to_vec())
                .collect::<Vec<_>>(),
            current.signatures()
        );
        manifest.paths[0].nar_size += 1;
        assert!(refresh_input_signatures(&mut manifest, &endpoint).is_err());
    }
}
