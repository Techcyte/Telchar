//! Tests nomad transfer session contracts and failure boundaries, including path.

use telchar::nomad::protocol::{
    BuildOutcome, BuildResultMetadata, BuildSpecification, Direction, Frame, FrameKind,
    InputManifest, LogChunk, NamedOutput, NarMetadata, OutputReceipt, PathManifestEntry, PathSet,
    TransferSession, encode_metadata,
};

const HASH: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn path(hash: char, name: &str) -> String {
    format!("/nix/store/{}-{name}", hash.to_string().repeat(32))
}

fn manifest() -> InputManifest {
    let derivation_path = path('a', "build.drv");
    let output = path('c', "output");
    InputManifest {
        derivation_path: derivation_path.clone(),
        build: BuildSpecification {
            output_substitution: Default::default(),
            derivation_path: derivation_path.into_bytes(),
            outputs: vec![NamedOutput {
                name: b"out".to_vec(),
                path: output.clone().into_bytes(),
                hash_algorithm: Vec::new(),
                hash: Vec::new(),
            }],
            input_sources: vec![path('b', "input").into_bytes()],
            system: "x86_64-linux".to_owned(),
            required_system_features: vec![],
            builder: b"/bin/sh".to_vec(),
            arguments: vec![b"-e".to_vec()],
            environment: vec![
                (b"system".to_vec(), b"x86_64-linux".to_vec()),
                (b"builder".to_vec(), b"/bin/sh".to_vec()),
                (b"name".to_vec(), b"build".to_vec()),
                (b"out".to_vec(), output.clone().into_bytes()),
            ],
        },
        paths: vec![PathManifestEntry {
            signatures: Vec::new(),
            path: path('b', "input"),
            nar_hash: HASH.to_owned(),
            nar_size: 10,
            references: vec![],
            deriver: None,
            content_address: None,
        }],
        outputs: vec![output],
    }
}

fn frame<T: serde::Serialize>(kind: FrameKind, metadata: &T, payload: Vec<u8>) -> Frame {
    Frame::new(
        kind,
        encode_metadata(metadata, 4096).expect("metadata encodes"),
        payload,
    )
}

#[test]
fn inputless_fetch_manifest_completes_resolution_without_transfer() {
    let mut manifest = manifest();
    manifest.paths.clear();
    manifest.build.input_sources.clear();
    manifest.build.system = "builtin".to_owned();
    manifest.build.builder = b"builtin:fetchurl".to_vec();
    manifest.build.environment.clear();
    manifest.build.outputs[0].hash_algorithm = b"sha256".to_vec();
    manifest.build.outputs[0].hash = HASH.as_bytes().to_vec();
    let mut inputs =
        telchar::nomad::protocol::InputTransferSession::new(manifest.clone(), 8, 32, 32)
            .expect("inputless fetch manifest admits");
    assert!(inputs.ready_to_build().is_err());
    inputs
        .record_valid_paths(PathSet { paths: vec![] })
        .unwrap();
    assert!(inputs.request_unresolved().unwrap().paths.is_empty());
    inputs.ready_to_build().unwrap();
    manifest
        .build
        .input_sources
        .push(path('b', "input").into_bytes());
    assert!(manifest.validate(8, 32).is_err());
}

#[test]
fn rejects_manifest_when_exact_build_specification_disagrees() {
    let mut manifest = manifest();
    manifest.build.outputs[0].path = path('d', "foreign").into_bytes();

    assert!(TransferSession::new(manifest, 8, 32, 32, 32, 32, 16, 4096).is_err());
}

#[test]
fn input_request_accepts_exact_unresolved_permutation_only() {
    let mut manifest = manifest();
    manifest.paths.push(PathManifestEntry {
        signatures: Vec::new(),
        path: path('d', "second-input"),
        nar_hash: HASH.to_owned(),
        nar_size: 10,
        references: vec![],
        deriver: None,
        content_address: None,
    });
    let first = manifest.paths[0].path.clone();
    let second = manifest.paths[1].path.clone();
    let mut accepted = TransferSession::new(manifest.clone(), 8, 32, 32, 32, 32, 16, 4096)
        .expect("session creates");
    accepted
        .accept(
            Direction::WorkerToGateway,
            frame(FrameKind::ValidPaths, &PathSet { paths: vec![] }, vec![]),
        )
        .expect("valid paths accepts");
    accepted
        .accept(
            Direction::WorkerToGateway,
            frame(
                FrameKind::InputRequest,
                &PathSet {
                    paths: vec![second.clone(), first.clone()],
                },
                vec![],
            ),
        )
        .expect("exact unresolved permutation accepts");

    for requested in [
        vec![first.clone()],
        vec![first.clone(), first.clone()],
        vec![first, path('e', "foreign")],
    ] {
        let mut rejected = TransferSession::new(manifest.clone(), 8, 32, 32, 32, 32, 16, 4096)
            .expect("session creates");
        rejected
            .accept(
                Direction::WorkerToGateway,
                frame(FrameKind::ValidPaths, &PathSet { paths: vec![] }, vec![]),
            )
            .expect("valid paths accepts");
        assert!(
            rejected
                .accept(
                    Direction::WorkerToGateway,
                    frame(
                        FrameKind::InputRequest,
                        &PathSet { paths: requested },
                        vec![],
                    ),
                )
                .is_err()
        );
    }
}

#[test]
fn validates_complete_selective_transfer_sequence() {
    let manifest = manifest();
    let input = manifest.paths[0].path.clone();
    let output = manifest.outputs[0].clone();
    let mut session =
        TransferSession::new(manifest, 8, 32, 32, 32, 32, 16, 4096).expect("session creates");

    session
        .accept(
            Direction::WorkerToGateway,
            frame(FrameKind::ValidPaths, &PathSet { paths: vec![] }, vec![]),
        )
        .expect("valid paths accepts");
    session
        .accept(
            Direction::WorkerToGateway,
            frame(
                FrameKind::InputRequest,
                &PathSet {
                    paths: vec![input.clone()],
                },
                vec![],
            ),
        )
        .expect("input request accepts");
    session
        .accept(
            Direction::GatewayToWorker,
            frame(
                FrameKind::InputNar,
                &NarMetadata {
                    path: input,
                    nar_hash: HASH.to_owned(),
                    nar_size: 10,
                    offset: 0,
                    final_chunk: true,
                },
                vec![0; 10],
            ),
        )
        .expect("input NAR accepts");
    session
        .accept(
            Direction::WorkerToGateway,
            frame(FrameKind::BuildStarted, &json_build_started(), vec![]),
        )
        .expect("build start accepts");
    session
        .accept(
            Direction::WorkerToGateway,
            frame(
                FrameKind::LogChunk,
                &LogChunk { sequence: 0 },
                b"log".to_vec(),
            ),
        )
        .expect("log accepts");
    session
        .accept(
            Direction::WorkerToGateway,
            frame(
                FrameKind::OutputMetadata,
                &PathManifestEntry {
                    signatures: Vec::new(),
                    path: output.clone(),
                    nar_hash: HASH.to_owned(),
                    nar_size: 12,
                    references: vec![],
                    deriver: None,
                    content_address: None,
                },
                vec![],
            ),
        )
        .expect("output metadata accepts");
    session
        .accept(
            Direction::WorkerToGateway,
            frame(
                FrameKind::OutputNar,
                &NarMetadata {
                    path: output.clone(),
                    nar_hash: HASH.to_owned(),
                    nar_size: 12,
                    offset: 0,
                    final_chunk: true,
                },
                vec![0; 12],
            ),
        )
        .expect("output NAR accepts");
    session
        .accept(
            Direction::GatewayToWorker,
            frame(
                FrameKind::OutputReceipt,
                &OutputReceipt {
                    path: output,
                    accepted: true,
                },
                vec![],
            ),
        )
        .expect("receipt accepts");
    session
        .accept(
            Direction::WorkerToGateway,
            frame(
                FrameKind::BuildResult,
                &BuildResultMetadata {
                    outcome: BuildOutcome::Built,
                    diagnostic: None,
                    nix_failure: None,
                },
                vec![],
            ),
        )
        .expect("terminal success accepts");
    assert!(session.is_complete());
}

fn json_build_started() -> serde_json::Value {
    serde_json::json!({"derivation_path": path('a', "build.drv")})
}

#[test]
fn rejects_log_sequence_gaps_payload_misuse_and_early_success() {
    let manifest = manifest();
    let mut session =
        TransferSession::new(manifest, 8, 32, 32, 32, 32, 4, 4096).expect("session creates");
    session
        .accept(
            Direction::WorkerToGateway,
            frame(
                FrameKind::ValidPaths,
                &PathSet {
                    paths: vec![path('b', "input")],
                },
                vec![],
            ),
        )
        .expect("valid paths accepts");
    session
        .accept(
            Direction::WorkerToGateway,
            frame(FrameKind::InputRequest, &PathSet { paths: vec![] }, vec![]),
        )
        .expect("empty request accepts");
    session
        .accept(
            Direction::WorkerToGateway,
            frame(FrameKind::BuildStarted, &json_build_started(), vec![]),
        )
        .expect("build starts");
    assert!(
        session
            .accept(
                Direction::WorkerToGateway,
                frame(
                    FrameKind::LogChunk,
                    &LogChunk { sequence: 1 },
                    b"gap".to_vec()
                ),
            )
            .is_err()
    );
    assert!(
        session
            .accept(
                Direction::WorkerToGateway,
                frame(
                    FrameKind::LogChunk,
                    &LogChunk { sequence: 0 },
                    b"large".to_vec()
                ),
            )
            .is_err()
    );
    assert!(
        session
            .accept(
                Direction::WorkerToGateway,
                frame(
                    FrameKind::BuildResult,
                    &BuildResultMetadata {
                        outcome: BuildOutcome::Built,
                        diagnostic: None,
                        nix_failure: None,
                    },
                    vec![],
                ),
            )
            .is_err()
    );
}
