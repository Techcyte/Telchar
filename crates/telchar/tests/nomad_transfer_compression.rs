//! Negotiated per-NAR codec behavior, including legacy wire compatibility.
use sha2::{Digest, Sha256};
use telchar::nomad::protocol::{Frame, FrameKind, NarMetadata, encode_metadata};
use telchar::nomad::transfer_codec::{NarDecoder, NarEncoder, TransferCompression};

fn raw_frame(bytes: &[u8], offset: u64, final_chunk: bool, all: &[u8]) -> Frame {
    Frame::new(
        FrameKind::InputNar,
        encode_metadata(
            &NarMetadata {
                path: "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-input".into(),
                nar_hash: Sha256::digest(all)
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect(),
                nar_size: all.len() as u64,
                offset,
                final_chunk,
            },
            4096,
        )
        .unwrap(),
        bytes.to_vec(),
    )
}

#[test]
fn compressed_and_uncompressed_multichunk_roundtrip() {
    let all = vec![b'x'; 8192];
    for codec in [TransferCompression::None, TransferCompression::Zstd] {
        let mut encoder = NarEncoder::new(codec).unwrap();
        let mut decoder = NarDecoder::new(codec, 1024).unwrap();
        let mut encoded = 0;
        for (index, chunk) in all.chunks(1024).enumerate() {
            let raw = raw_frame(chunk, (index * 1024) as u64, index == 7, &all);
            let wire = encoder.encode(raw.clone(), 4096).unwrap();
            encoded += wire.payload().len();
            if codec == TransferCompression::None {
                assert_eq!(wire, raw);
            }
            assert_eq!(decoder.decode(wire, 4096).unwrap(), raw);
        }
        if codec == TransferCompression::Zstd {
            assert!(encoded < all.len() / 4);
        }
    }
}

#[test]
fn corrupt_truncated_trailing_reordered_and_wrong_hash_fail_closed() {
    let all = vec![42; 2048];
    let raw = raw_frame(&all, 0, true, &all);
    let wire = NarEncoder::new(TransferCompression::Zstd)
        .unwrap()
        .encode(raw, 4096)
        .unwrap();
    let mut corrupt = wire.payload().to_vec();
    corrupt[0] ^= 1;
    let mut truncated = wire.payload().to_vec();
    truncated.pop();
    let mut trailing = wire.payload().to_vec();
    trailing.push(0);
    let mut concatenated = wire.payload().to_vec();
    concatenated.extend_from_slice(wire.payload());
    for payload in [corrupt, truncated, trailing, concatenated] {
        let mut decoder = NarDecoder::new(TransferCompression::Zstd, 2048).unwrap();
        assert!(
            decoder
                .decode(
                    Frame::new(wire.kind(), wire.metadata().to_vec(), payload),
                    4096
                )
                .is_err()
        );
    }
    let mut decoder = NarDecoder::new(TransferCompression::Zstd, 1024).unwrap();
    assert!(
        decoder.decode(wire.clone(), 4096).is_err(),
        "expanded chunk bound"
    );
    let mut encoder = NarEncoder::new(TransferCompression::Zstd).unwrap();
    assert!(
        encoder
            .encode(raw_frame(&all, 1, true, &all), 4096)
            .is_err()
    );
    let mut wrong = raw_frame(&all, 0, true, &all);
    let mut meta: NarMetadata = serde_json::from_slice(wrong.metadata()).unwrap();
    meta.nar_hash = "0".repeat(64);
    wrong = Frame::new(wrong.kind(), encode_metadata(&meta, 4096).unwrap(), all);
    assert!(
        NarEncoder::new(TransferCompression::Zstd)
            .unwrap()
            .encode(wrong, 4096)
            .is_err()
    );
}

#[test]
fn legacy_auth_is_unchanged_and_either_side_can_decline() {
    use telchar::nomad::protocol::Authentication;
    use telchar::nomad::transfer_codec::{decode_offer, encode_offer};
    let legacy = br#"{"backend":"nomad","namespace":"default","job_id":"job","allocation_id":"alloc","task":"build","shared_build_digest":"digest","proof":{"mode":"workload-identity","token":"secret"}}"#;
    // The unchanged strict struct is the frozen legacy reader, not a new
    // optional-field struct pretending to be an old peer.
    let auth: Authentication = serde_json::from_slice(legacy).unwrap();
    assert_eq!(encode_offer(&auth, None, 4096).unwrap(), legacy);
    let (decoded, offer): (Authentication, _) = decode_offer(legacy, 4096).unwrap();
    assert_eq!(decoded, auth);
    assert_eq!(offer, None);
    for suffix in [
        ",\"transfer_compression\":null",
        ",\"transfer_compression\":\"zstd\",\"transfer_compression\":\"none\"",
    ] {
        let mut wire = legacy[..legacy.len() - 1].to_vec();
        wire.extend_from_slice(suffix.as_bytes());
        wire.push(b'}');
        assert!(decode_offer::<Authentication>(&wire, 4096).is_err());
    }
    for policy in [TransferCompression::None, TransferCompression::Zstd] {
        for offered in [
            None,
            Some(TransferCompression::None),
            Some(TransferCompression::Zstd),
        ] {
            let wire = encode_offer(&auth, offered, 4096).unwrap();
            let (decoded, actual): (Authentication, _) = decode_offer(&wire, 4096).unwrap();
            assert_eq!(decoded, auth);
            assert_eq!(actual, offered);
            let selected = policy.select(actual);
            assert_eq!(
                selected == TransferCompression::Zstd,
                policy == TransferCompression::Zstd && offered == Some(TransferCompression::Zstd)
            );
            if offered.is_some() {
                assert!(serde_json::from_slice::<Authentication>(&wire).is_err());
            }
        }
    }
    let invalid =
        String::from_utf8(encode_offer(&auth, Some(TransferCompression::Zstd), 4096).unwrap())
            .unwrap();
    assert!(
        decode_offer::<Authentication>(invalid.replace("\"zstd\"", "\"gzip\"").as_bytes(), 4096)
            .is_err()
    );
    assert!(
        decode_offer::<Authentication>(
            invalid
                .replace("\"backend\":", "\"unexpected\":true,\"backend\":")
                .as_bytes(),
            4096
        )
        .is_err()
    );
    assert!(
        decode_offer::<Authentication>(
            invalid
                .replace(
                    "\"token\":\"secret\"",
                    "\"token\":\"secret\",\"token\":\"other\""
                )
                .as_bytes(),
            4096
        )
        .is_err()
    );
    let duplicate = invalid.replace(
        "\"backend\":\"nomad\"",
        "\"backend\":\"nomad\",\"backend\":\"evil\"",
    );
    assert!(decode_offer::<Authentication>(duplicate.as_bytes(), 4096).is_err());
}

#[test]
fn incompressible_independent_nars_and_strict_frame_boundaries() {
    use telchar::nomad::protocol::decode_metadata;
    let mut state = 17_u64;
    let all = (0..8192)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect::<Vec<_>>();
    let mut encoder = NarEncoder::new(TransferCompression::Zstd).unwrap();
    let mut decoder = NarDecoder::new(TransferCompression::Zstd, 1024).unwrap();
    for _ in 0..3 {
        for (index, chunk) in all.chunks(1024).enumerate() {
            let raw = raw_frame(chunk, (index * 1024) as u64, index == 7, &all);
            let wire = encoder.encode(raw.clone(), 4096).unwrap();
            assert_eq!(decoder.decode(wire, 4096).unwrap(), raw);
        }
    }
    let wire = NarEncoder::new(TransferCompression::Zstd)
        .unwrap()
        .encode(raw_frame(&all, 0, true, &all), 4096)
        .unwrap();
    // Malicious declared raw size, hash, final marker, offsets, unknown fields,
    // dictionary id flag, skippable magic and oversized decoder window.
    for (key, value) in [
        ("nar_size", serde_json::json!(all.len() - 1)),
        ("nar_size", serde_json::json!(all.len() + 1)),
        ("nar_hash", serde_json::json!("0".repeat(64))),
        ("offset", serde_json::json!(1)),
        ("encoded_offset", serde_json::json!(1)),
        ("final_chunk", serde_json::json!(false)),
        ("unexpected", serde_json::json!(true)),
    ] {
        let mut metadata: serde_json::Value = decode_metadata(wire.metadata(), 4096).unwrap();
        metadata[key] = value;
        let malformed = Frame::new(
            wire.kind(),
            encode_metadata(&metadata, 4096).unwrap(),
            wire.payload().to_vec(),
        );
        assert!(
            NarDecoder::new(TransferCompression::Zstd, all.len())
                .unwrap()
                .decode(malformed, 4096)
                .is_err(),
            "{key}"
        );
    }
    for position in [0, 4, 5] {
        let mut payload = wire.payload().to_vec();
        match position {
            0 => payload[..4].copy_from_slice(&[0x50, 0x2a, 0x4d, 0x18]),
            4 => payload[4] |= 1,
            5 => payload[5] = 0x70, // windowLog 24, exceeds negotiated 23
            _ => unreachable!(),
        }
        let malformed = Frame::new(wire.kind(), wire.metadata().to_vec(), payload);
        assert!(
            NarDecoder::new(TransferCompression::Zstd, all.len())
                .unwrap()
                .decode(malformed, 4096)
                .is_err()
        );
    }
    let empty = Frame::new(wire.kind(), wire.metadata().to_vec(), vec![]);
    assert!(
        NarDecoder::new(TransferCompression::Zstd, all.len())
            .unwrap()
            .decode(empty, 4096)
            .is_err()
    );
    assert!(
        NarDecoder::new(TransferCompression::Zstd, all.len())
            .unwrap()
            .decode(
                Frame::new(wire.kind(), wire.metadata().to_vec(), vec![0; 20000]),
                4096
            )
            .is_err()
    );
}
