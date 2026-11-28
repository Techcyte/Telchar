//! Tests build result contract contracts and failure boundaries, including writes latest empty success result matching pinned field order.

use nix_worker_protocol::{
    ProtocolSessionLimits, WorkerOperation, WorkerReader, WorkerVersion,
    write_build_derivation_success_response, write_build_paths_with_results_success_response,
    write_worker_byte_string, write_worker_integer,
};

#[test]
fn decodes_bounded_build_paths_with_results_request() {
    let target = b"/nix/store/00000000000000000000000000000000-contract.drv!*";
    let mut wire = Vec::new();
    write_worker_integer(&mut wire, 46);
    write_worker_integer(&mut wire, 1);
    write_worker_byte_string(&mut wire, target);
    write_worker_integer(&mut wire, 0);
    let mut reader = WorkerReader::new(wire.as_slice(), ProtocolSessionLimits::DEFAULT);

    assert_eq!(
        reader.read_operation().unwrap(),
        WorkerOperation::BuildPathsWithResults
    );
    let request = reader.complete_build_paths_with_results().unwrap();
    assert_eq!(request.targets(), &[target.to_vec()]);
    assert_eq!(request.build_mode(), 0);
}

#[test]
fn duplicate_build_targets_preserve_request_order() {
    let target = b"/nix/store/00000000000000000000000000000000-contract.drv!out";
    let mut wire = Vec::new();
    write_worker_integer(&mut wire, 2);
    for _ in 0..2 {
        write_worker_byte_string(&mut wire, target);
    }
    write_worker_integer(&mut wire, 0);
    let mut reader = WorkerReader::new(wire.as_slice(), ProtocolSessionLimits::DEFAULT);
    assert_eq!(
        reader
            .complete_build_paths_with_results()
            .unwrap()
            .targets(),
        &[target.to_vec(), target.to_vec()]
    );
}

#[test]
fn mixed_target_results_have_exact_wire_framing() {
    use nix_worker_protocol::{BuildPathResult, write_build_paths_with_results_response};
    let target = b"/nix/store/00000000000000000000000000000000-contract.drv!out";
    for minor in [28, 29, 37, 38] {
        let mut actual = Vec::new();
        write_build_paths_with_results_response(
            &mut actual,
            WorkerVersion::new(1, minor),
            [
                BuildPathResult {
                    target,
                    status: 0,
                    message: "",
                    outputs: &[],
                },
                BuildPathResult {
                    target,
                    status: 3,
                    message: "builder failed",
                    outputs: &[],
                },
                BuildPathResult {
                    target,
                    status: 10,
                    message: "1 dependency failed",
                    outputs: &[],
                },
                BuildPathResult {
                    target,
                    status: 2,
                    message: "",
                    outputs: &[],
                },
            ],
        )
        .unwrap();
        let mut expected = Vec::new();
        write_worker_integer(&mut expected, nix_worker_protocol::STDERR_LAST);
        write_worker_integer(&mut expected, 4);
        for (status, message) in [
            (0, ""),
            (3, "builder failed"),
            (10, "1 dependency failed"),
            (2, ""),
        ] {
            write_worker_byte_string(&mut expected, target);
            write_worker_integer(&mut expected, status);
            write_worker_byte_string(&mut expected, message.as_bytes());
            for _ in 0..if minor >= 37 {
                7
            } else if minor >= 29 {
                5
            } else {
                1
            } {
                write_worker_integer(&mut expected, 0);
            }
        }
        assert_eq!(actual, expected);
    }
    let mut actual = Vec::new();
    assert!(
        write_build_paths_with_results_response(
            &mut actual,
            WorkerVersion::new(1, 38),
            [
                BuildPathResult {
                    target,
                    status: 0,
                    message: "",
                    outputs: &[],
                },
                BuildPathResult {
                    target,
                    status: 15,
                    message: "invalid",
                    outputs: &[],
                },
            ]
        )
        .is_err()
    );
    assert!(actual.is_empty());
}

#[test]
fn writes_keyed_build_paths_success_result() {
    let mut output = Vec::new();
    let target = b"/nix/store/00000000000000000000000000000000-contract.drv!*";

    write_build_paths_with_results_success_response(
        &mut output,
        WorkerVersion::new(1, 38),
        [(target.as_slice(), false)],
    )
    .expect("keyed success response writes");

    let mut input = output.as_slice();
    assert_eq!(read_integer(&mut input), nix_worker_protocol::STDERR_LAST);
    assert_eq!(read_integer(&mut input), 1, "one keyed result");
    assert_eq!(read_string(&mut input), target);
    assert_eq!(read_integer(&mut input), 0, "Built status");
    assert_eq!(read_string(&mut input), b"");
    for _ in 0..6 {
        assert_eq!(read_integer(&mut input), 0);
    }
    assert_eq!(read_integer(&mut input), 0, "no CA realisations");
    assert!(input.is_empty());
}

#[test]
fn writes_latest_empty_success_result_matching_pinned_field_order() {
    let mut output = Vec::new();

    write_build_derivation_success_response(&mut output, WorkerVersion::new(1, 38), false, &[])
        .expect("success response writes");

    let mut input = output.as_slice();
    assert_eq!(read_integer(&mut input), nix_worker_protocol::STDERR_LAST);
    assert_eq!(read_integer(&mut input), 0, "Built status");
    assert_eq!(read_string(&mut input), b"");
    assert_eq!(read_integer(&mut input), 0, "times built");
    assert_eq!(read_integer(&mut input), 0, "not nondeterministic");
    assert_eq!(read_integer(&mut input), 0, "start time");
    assert_eq!(read_integer(&mut input), 0, "stop time");
    assert_eq!(read_integer(&mut input), 0, "no user CPU duration");
    assert_eq!(read_integer(&mut input), 0, "no system CPU duration");
    assert_eq!(read_integer(&mut input), 0, "no CA realisations");
    assert!(input.is_empty());
}

#[test]
fn writes_already_valid_status_and_respects_version_gates() {
    let mut output = Vec::new();

    write_build_derivation_success_response(&mut output, WorkerVersion::new(1, 27), true, &[])
        .expect("success response writes");

    let mut input = output.as_slice();
    assert_eq!(read_integer(&mut input), nix_worker_protocol::STDERR_LAST);
    assert_eq!(read_integer(&mut input), 2, "AlreadyValid status");
    assert_eq!(read_string(&mut input), b"");
    assert!(input.is_empty());
}

#[test]
fn direct_store_results_include_output_realizations() {
    use nix_worker_protocol::{
        BuildOutput, BuildPathResult, write_build_paths_with_results_response,
    };
    let id = format!("sha256:{}!out", "1".repeat(64));
    let path = "/nix/store/00000000000000000000000000000000-contract";
    let result = BuildOutput::new(id.clone(), path.to_owned()).unwrap();
    let target = b"/nix/store/00000000000000000000000000000000-contract.drv!out";
    let mut actual = Vec::new();
    write_build_paths_with_results_response(
        &mut actual,
        WorkerVersion::new(1, 38),
        [BuildPathResult {
            target,
            status: 0,
            message: "",
            outputs: &[result],
        }],
    )
    .unwrap();
    let mut expected = Vec::new();
    write_worker_integer(&mut expected, nix_worker_protocol::STDERR_LAST);
    write_worker_integer(&mut expected, 1);
    write_worker_byte_string(&mut expected, target);
    write_worker_integer(&mut expected, 0);
    write_worker_byte_string(&mut expected, b"");
    for _ in 0..6 {
        write_worker_integer(&mut expected, 0);
    }
    write_worker_integer(&mut expected, 1);
    write_worker_byte_string(&mut expected, id.as_bytes());
    write_worker_byte_string(&mut expected, serde_json::json!({"id":id,"outPath":"00000000000000000000000000000000-contract","signatures":[],"dependentRealisations":{}}).to_string().as_bytes());
    assert_eq!(actual, expected);
}

#[test]
fn writes_output_realizations_in_build_derivation_success() {
    let id = format!("sha256:{}!out", "1".repeat(64));
    let path = "/nix/store/00000000000000000000000000000000-contract";
    let result = nix_worker_protocol::BuildOutput::new(id.clone(), path.to_owned()).unwrap();
    for already_valid in [false, true] {
        let mut output = Vec::new();
        write_build_derivation_success_response(
            &mut output,
            WorkerVersion::new(1, 38),
            already_valid,
            std::slice::from_ref(&result),
        )
        .unwrap();
        let mut input = output.as_slice();
        assert_eq!(read_integer(&mut input), nix_worker_protocol::STDERR_LAST);
        assert_eq!(read_integer(&mut input), if already_valid { 2 } else { 0 });
        assert_eq!(read_string(&mut input), b"");
        for _ in 0..6 {
            assert_eq!(read_integer(&mut input), 0);
        }
        assert_eq!(read_integer(&mut input), 1);
        assert_eq!(read_string(&mut input), id.as_bytes());
        let value: serde_json::Value = serde_json::from_slice(read_string(&mut input)).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "id": id, "outPath": "00000000000000000000000000000000-contract",
                "signatures": [], "dependentRealisations": {},
            })
        );
        assert!(input.is_empty());
    }
}

fn read_integer(input: &mut &[u8]) -> u64 {
    let (value, rest) = input.split_at(8);
    *input = rest;
    u64::from_le_bytes(value.try_into().expect("integer width"))
}

fn read_string<'a>(input: &mut &'a [u8]) -> &'a [u8] {
    let length = read_integer(input) as usize;
    let (value, rest) = input.split_at(length);
    let padding = (8 - length % 8) % 8;
    *input = &rest[padding..];
    value
}

#[test]
fn writes_normal_failed_results_with_exact_versioned_trailers() {
    let target = b"/nix/store/00000000000000000000000000000000-contract.drv!*";
    for minor in [27, 28, 29, 36, 37, 38] {
        for keyed in [false, true] {
            let mut output = Vec::new();
            nix_worker_protocol::write_build_failure_response(
                &mut output,
                WorkerVersion::new(1, minor),
                keyed.then_some(target.as_slice()),
                4,
                "builder failed with exit code 3",
            )
            .unwrap();
            let mut input = output.as_slice();
            assert_eq!(read_integer(&mut input), nix_worker_protocol::STDERR_LAST);
            if keyed {
                assert_eq!(read_integer(&mut input), 1);
                assert_eq!(read_string(&mut input), target);
            }
            assert_eq!(read_integer(&mut input), 4);
            assert_eq!(read_string(&mut input), b"builder failed with exit code 3");
            if minor >= 29 {
                for _ in 0..4 {
                    assert_eq!(read_integer(&mut input), 0);
                }
            }
            if minor >= 37 {
                for _ in 0..2 {
                    assert_eq!(read_integer(&mut input), 0);
                }
            }
            if minor >= 28 {
                assert_eq!(read_integer(&mut input), 0);
            }
            assert!(input.is_empty());
        }
    }
}

#[test]
fn rejects_invalid_or_oversized_failure_before_writing() {
    for (status, message) in [
        (0, "bad".to_owned()),
        (15, "bad".to_owned()),
        (
            4,
            "x".repeat(nix_worker_protocol::MAXIMUM_BUILD_FAILURE_MESSAGE_BYTES + 1),
        ),
    ] {
        let mut output = Vec::new();
        assert!(
            nix_worker_protocol::write_build_failure_response(
                &mut output,
                WorkerVersion::new(1, 38),
                None,
                status,
                &message
            )
            .is_err()
        );
        assert!(output.is_empty());
    }
}
