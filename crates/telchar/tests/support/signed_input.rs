//! Real signed input-addressed Nix objects for outbound transfer tests.

use super::{GatewayStoreConnection, GatewayStoreEndpoint};
use std::path::Path;
use std::process::Command;

pub fn add_input(endpoint: &GatewayStoreEndpoint, root: &Path) -> String {
    let path = "/nix/store/11111111111111111111111111111111-signed-transfer-input";
    let source = root.join("signed-input");
    std::fs::write(&source, "signed transfer input").unwrap();
    let dumped = Command::new("nix-store")
        .arg("--dump")
        .arg(source)
        .output()
        .unwrap();
    assert!(dumped.status.success(), "{dumped:?}");
    use sha2::Digest;
    let hash = sha2::Sha256::digest(&dumped.stdout)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let info = nix_worker_protocol::AddToStoreNarInfo {
        path: path.as_bytes(),
        deriver: None,
        nar_hash_hex: &hash,
        references: &[],
        registration_time: 0,
        nar_size: dumped.stdout.len() as u64,
        ultimate: false,
        signatures: &[],
        content_address: None,
    };
    GatewayStoreConnection::connect(endpoint)
        .unwrap()
        .add_to_store_nar(&info, &mut dumped.stdout.as_slice(), false, true)
        .unwrap();
    path.to_owned()
}

pub fn sign_input(endpoint: &GatewayStoreEndpoint, root: &Path, path: &str) -> String {
    let mut public_keys = Vec::new();
    for name in ["input-one.test-1", "input-two.test-1"] {
        let secret = root.join(format!("{name}.key"));
        let public = root.join(format!("{name}.pub"));
        let generated = Command::new("nix-store")
            .args(["--generate-binary-cache-key", name])
            .arg(&secret)
            .arg(&public)
            .output()
            .unwrap();
        assert!(generated.status.success());
        let signed = Command::new("nix")
            .args([
                "--extra-experimental-features",
                "nix-command",
                "store",
                "sign",
                "--store",
                &endpoint.to_string(),
                "--key-file",
            ])
            .arg(secret)
            .arg(path)
            .output()
            .unwrap();
        assert!(signed.status.success());
        assert_eq!(signed.stderr, b"added 1 signatures\n");
        public_keys.push(std::fs::read_to_string(public).unwrap().trim().to_owned());
    }
    public_keys.join(" ")
}

pub fn verify_input(store_uri: &str, path: &str, keys: &str) {
    let verified = Command::new("nix")
        .args([
            "--extra-experimental-features",
            "nix-command",
            "store",
            "verify",
            "--store",
            store_uri,
            "--no-contents",
            "--sigs-needed",
            "2",
            "--option",
            "trusted-public-keys",
            keys,
            path,
        ])
        .output()
        .unwrap();
    assert!(verified.status.success(), "{verified:?}");
}
