//! Substitution deadlines must interrupt the handshake as well as the query.
use super::*;
use std::io::Read;
use std::os::unix::net::UnixListener;

#[test]
fn substitution_deadline_interrupts_blocked_handshake_and_joins() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("daemon");
    let listener = UnixListener::bind(&path).unwrap();
    let endpoint =
        super::super::daemon::GatewayStoreEndpoint::parse(&format!("unix://{}", path.display()))
            .unwrap();
    let daemon = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut greeting = [0; 16];
        stream.read_exact(&mut greeting).unwrap();
        let mut byte = [0];
        assert_eq!(
            stream.read(&mut byte).unwrap(),
            0,
            "watchdog must shutdown the stalled handshake"
        );
    });
    let error = substitute_inputs(&endpoint, &[], Duration::from_millis(100)).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    daemon.join().unwrap();
}

#[test]
fn valid_input_responses_cannot_expand_authority_or_duplicate_paths() {
    let allowed = vec![b"allowed".to_vec()];
    assert!(validate_valid_paths(&allowed, &allowed).is_ok());
    assert!(validate_valid_paths(&allowed, &[]).is_ok());
    assert!(validate_valid_paths(&allowed, &[b"foreign".to_vec()]).is_err());
    assert!(validate_valid_paths(&allowed, &[allowed[0].clone(), allowed[0].clone()]).is_err());
}
