//! Exercises client bulk uploads through the production request decoder.
use nix_worker_protocol::*;
use std::io::{self, Cursor, Read, Write};

struct Stream {
    input: Cursor<Vec<u8>>,
    output: Vec<u8>,
}
impl Read for Stream {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        self.input.read(b)
    }
}
impl Write for Stream {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.output.extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
fn client() -> WorkerClient<Stream> {
    let mut input = Vec::new();
    for value in [SERVER_WORKER_MAGIC, LATEST_WORKER_VERSION.to_wire(), 0] {
        write_worker_integer(&mut input, value);
    }
    write_worker_byte_string(&mut input, b"2.34.9");
    for value in [1, STDERR_LAST, STDERR_LAST] {
        write_worker_integer(&mut input, value);
    }
    WorkerClient::connect(Stream {
        input: Cursor::new(input),
        output: Vec::new(),
    })
    .unwrap()
}
const PATH: &[u8] = b"/nix/store/0123456789abcdfghijklmnpqrsvwxyz-input";
fn info(size: u64) -> AddToStoreNarInfo<'static> {
    AddToStoreNarInfo {
        path: PATH,
        deriver: None,
        nar_hash_hex: "0000000000000000000000000000000000000000000000000000000000000000",
        references: &[],
        registration_time: 0,
        nar_size: size,
        ultimate: false,
        signatures: &[],
        content_address: None,
    }
}
#[test]
fn bulk_upload_stream_decodes_metadata_and_exact_body() {
    let mut client = client();
    let mut second = info(8);
    second.path = b"/nix/store/1123456789abcdfghijklmnpqrsvwxyz-input";
    client
        .add_multiple_to_store(
            &[info(8), second],
            |index, sink| sink.write_all(if index == 0 { b"nar-body" } else { b"next-nar" }),
            false,
            true,
        )
        .unwrap();
    let wire = client.into_inner().output;
    // Handshake writes magic, version, feature count, affinity and reserve words.
    let mut reader = WorkerReader::new(&wire[40..], ProtocolSessionLimits::DEFAULT);
    assert_eq!(
        reader.read_operation().unwrap(),
        WorkerOperation::AddMultipleToStore
    );
    let mut index = 0;
    let request = reader
        .complete_add_multiple_to_store(LATEST_WORKER_VERSION, |metadata, source| {
            assert_eq!(
                metadata.path(),
                if index == 0 {
                    PATH
                } else {
                    b"/nix/store/1123456789abcdfghijklmnpqrsvwxyz-input"
                }
            );
            let mut body = Vec::new();
            source.read_to_end(&mut body)?;
            assert_eq!(body, if index == 0 { b"nar-body" } else { b"next-nar" });
            index += 1;
            Ok(())
        })
        .unwrap();
    assert_eq!(request.object_count(), 2);
    assert_eq!(index, 2);
}
#[test]
fn bulk_upload_rejects_truncated_body() {
    let mut client = client();
    assert!(
        client
            .add_multiple_to_store(
                &[info(9)],
                |_, sink| { sink.write_all(b"short") },
                false,
                true
            )
            .is_err()
    );
}

#[test]
fn bulk_upload_rejects_overflow_and_duplicate_paths() {
    let mut overflowing = client();
    let error = overflowing
        .add_multiple_to_store(&[info(2)], |_, sink| sink.write_all(b"three"), false, true)
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    let mut duplicate = client();
    let mut called = false;
    assert!(
        duplicate
            .add_multiple_to_store(
                &[info(0), info(0)],
                |_, _| {
                    called = true;
                    Ok(())
                },
                false,
                true
            )
            .is_err()
    );
    assert!(!called);
    assert_eq!(duplicate.into_inner().output.len(), 40);
}

#[test]
fn bulk_upload_requires_daemon_completion() {
    let stream = client().into_inner();
    let mut input = stream.input.into_inner();
    input.truncate(input.len() - 8);
    let mut rejected = WorkerClient::connect(Stream {
        input: Cursor::new(input),
        output: Vec::new(),
    })
    .unwrap();
    let error = rejected
        .add_multiple_to_store(&[info(0)], |_, _| Ok(()), false, true)
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
}
