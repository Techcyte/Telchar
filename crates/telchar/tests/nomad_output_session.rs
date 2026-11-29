//! Tests nomad output session contracts and failure boundaries, including output.

use telchar::nomad::protocol::{
    BuildOutcome, BuildResultMetadata, OutputReceipt, OutputTransferSession, PathManifestEntry,
};

const HASH: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn output(name: &str) -> String {
    format!("/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-{name}")
}

#[test]
fn completes_only_after_every_exact_output_is_received_and_accepted() {
    let first = output("first");
    let second = output("second");
    let mut session =
        OutputTransferSession::new(vec![first.clone(), second.clone()], 8, 1024, 2048, 256)
            .expect("session creates");

    session
        .declare(PathManifestEntry {
            signatures: Vec::new(),
            path: first.clone(),
            nar_hash: HASH.to_owned(),
            nar_size: 10,
            references: vec![],
            deriver: None,
            content_address: None,
        })
        .expect("first output declares");
    session
        .receive_nar_chunk(&first, 0, 10, true)
        .expect("first NAR receives");
    session
        .record_receipt(OutputReceipt {
            path: first.clone(),
            accepted: true,
        })
        .expect("first receipt records");
    assert!(
        session
            .finish(&BuildResultMetadata {
                outcome: BuildOutcome::AlreadyValid,
                diagnostic: None,
                nix_failure: None,
            })
            .is_err()
    );

    session
        .declare(PathManifestEntry {
            signatures: Vec::new(),
            path: second.clone(),
            nar_hash: HASH.to_owned(),
            nar_size: 20,
            references: vec![],
            deriver: None,
            content_address: None,
        })
        .expect("second output declares");
    session
        .receive_nar_chunk(&second, 0, 8, false)
        .expect("first second-output chunk receives");
    assert!(session.receive_nar_chunk(&second, 7, 4, false).is_err());
    assert!(session.receive_nar_chunk(&second, 8, 4, true).is_err());
    session
        .receive_nar_chunk(&second, 8, 12, true)
        .expect("second NAR receives");
    session
        .record_receipt(OutputReceipt {
            path: second,
            accepted: true,
        })
        .expect("second receipt records");
    session
        .finish(&BuildResultMetadata {
            outcome: BuildOutcome::AlreadyValid,
            diagnostic: None,
            nix_failure: None,
        })
        .expect("exact terminal success accepts");
    assert!(session.is_complete());
}

#[test]
fn accepts_bounded_output_references_independent_of_output_count() {
    let expected = output("expected");
    let mut session = OutputTransferSession::new(vec![expected.clone()], 3, 1024, 1024, 256)
        .expect("session creates");

    session
        .declare(PathManifestEntry {
            signatures: Vec::new(),
            path: expected,
            nar_hash: HASH.to_owned(),
            nar_size: 10,
            references: vec![output("first"), output("second"), output("third")],
            deriver: None,
            content_address: None,
        })
        .expect("bounded references declare");
}

#[test]
fn rejects_unbounded_output_signatures() {
    let path = output("signed");
    for signatures in [
        vec!["signature".to_owned(); 257],
        vec!["s".repeat(4097)],
        vec!["signer:bad\0signature".to_owned()],
    ] {
        let mut session =
            OutputTransferSession::new(vec![path.clone()], 3, 1024, 1024, 256).unwrap();
        let error = session
            .declare(PathManifestEntry {
                signatures,
                path: path.clone(),
                nar_hash: HASH.to_owned(),
                nar_size: 10,
                references: vec![],
                deriver: None,
                content_address: None,
            })
            .unwrap_err();
        assert_eq!(error.to_string(), "Nomad transfer signatures exceed limit");
    }
}

#[test]
fn rejects_foreign_duplicate_oversized_and_out_of_order_outputs() {
    let expected = output("expected");
    let mut session =
        OutputTransferSession::new(vec![expected.clone()], 8, 16, 16, 16).expect("session creates");
    assert!(
        session
            .declare(PathManifestEntry {
                signatures: Vec::new(),
                path: output("foreign"),
                nar_hash: HASH.to_owned(),
                nar_size: 1,
                references: vec![],
                deriver: None,
                content_address: None,
            })
            .is_err()
    );
    assert!(session.receive_nar_chunk(&expected, 0, 1, true).is_err());
    assert!(
        session
            .declare(PathManifestEntry {
                signatures: Vec::new(),
                path: expected.clone(),
                nar_hash: HASH.to_owned(),
                nar_size: 17,
                references: vec![],
                deriver: None,
                content_address: None,
            })
            .is_err()
    );

    session
        .declare(PathManifestEntry {
            signatures: Vec::new(),
            path: expected.clone(),
            nar_hash: HASH.to_owned(),
            nar_size: 16,
            references: vec![],
            deriver: None,
            content_address: None,
        })
        .expect("expected output declares");
    assert!(
        session
            .declare(PathManifestEntry {
                signatures: Vec::new(),
                path: expected.clone(),
                nar_hash: HASH.to_owned(),
                nar_size: 16,
                references: vec![],
                deriver: None,
                content_address: None,
            })
            .is_err()
    );
    assert!(session.receive_nar_chunk(&expected, 0, 15, true).is_err());
    session
        .receive_nar_chunk(&expected, 0, 16, true)
        .expect("exact NAR receives");
    assert!(session.receive_nar_chunk(&expected, 0, 16, true).is_err());
    assert!(
        session
            .record_receipt(OutputReceipt {
                path: expected.clone(),
                accepted: false,
            })
            .is_err()
    );
    session
        .record_receipt(OutputReceipt {
            path: expected,
            accepted: true,
        })
        .expect("accepted receipt records");
}

#[test]
fn permits_bounded_terminal_failure_without_outputs() {
    let mut session = OutputTransferSession::new(vec![output("expected")], 8, 16, 16, 16)
        .expect("session creates");
    session
        .finish(&BuildResultMetadata {
            outcome: BuildOutcome::Failed,
            diagnostic: Some("builder failed".to_owned()),
            nix_failure: None,
        })
        .expect("bounded failure accepts");
    assert!(session.is_complete());

    let mut oversized = OutputTransferSession::new(vec![output("expected")], 8, 16, 16, 16)
        .expect("session creates");
    assert!(
        oversized
            .finish(&BuildResultMetadata {
                outcome: BuildOutcome::Failed,
                diagnostic: Some("x".repeat(17)),
                nix_failure: None,
            })
            .is_err()
    );
}

#[test]
fn typed_nix_failure_is_bounded_and_cannot_be_a_success_or_infrastructure_diagnostic() {
    let failure = telchar::backend::BuildFailure {
        status: 4,
        message: "exit code 3".to_owned(),
    };
    let valid = BuildResultMetadata {
        outcome: BuildOutcome::Failed,
        diagnostic: None,
        nix_failure: Some(failure),
    };
    let mut session = OutputTransferSession::new(vec![output("expected")], 8, 16, 16, 16).unwrap();
    session.finish(&valid).unwrap();
    for invalid in [
        BuildResultMetadata {
            outcome: BuildOutcome::Built,
            ..valid.clone()
        },
        BuildResultMetadata {
            diagnostic: Some("infrastructure".to_owned()),
            ..valid.clone()
        },
        BuildResultMetadata {
            nix_failure: Some(telchar::backend::BuildFailure {
                status: 0,
                message: "bad".to_owned(),
            }),
            ..valid.clone()
        },
        BuildResultMetadata {
            nix_failure: Some(telchar::backend::BuildFailure {
                status: 4,
                message: "x".repeat(17),
            }),
            ..valid.clone()
        },
    ] {
        let mut session =
            OutputTransferSession::new(vec![output("expected")], 8, 16, 16, 16).unwrap();
        assert!(session.finish(&invalid).is_err());
    }
}
