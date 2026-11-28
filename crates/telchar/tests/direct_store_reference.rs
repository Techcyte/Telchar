//! Characterises direct-store replies from the pinned stock Nix daemon.

use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};

use nix_worker_protocol::{WorkerClient, WorkerOptions};

fn integer(input: &mut impl Read) -> u64 {
    let mut bytes = [0; 8];
    input.read_exact(&mut bytes).unwrap();
    u64::from_le_bytes(bytes)
}

fn string(input: &mut impl Read) -> String {
    let length = integer(input) as usize;
    let mut bytes = vec![0; length];
    input.read_exact(&mut bytes).unwrap();
    let mut padding = vec![0; (8 - length % 8) % 8];
    input.read_exact(&mut padding).unwrap();
    String::from_utf8(bytes).unwrap()
}

fn fields(input: &mut impl Read) {
    for _ in 0..integer(input) {
        match integer(input) {
            0 => {
                integer(input);
            }
            1 => {
                string(input);
            }
            kind => panic!("unexpected activity field {kind}"),
        }
    }
}

fn terminal(input: &mut impl Read) -> Option<String> {
    loop {
        match integer(input) {
            nix_worker_protocol::STDERR_LAST => return None,
            nix_worker_protocol::STDERR_NEXT => {
                string(input);
            }
            nix_worker_protocol::STDERR_START_ACTIVITY => {
                for _ in 0..3 {
                    integer(input);
                }
                string(input);
                fields(input);
                integer(input);
            }
            nix_worker_protocol::STDERR_STOP_ACTIVITY => {
                integer(input);
            }
            nix_worker_protocol::STDERR_RESULT => {
                integer(input);
                integer(input);
                fields(input);
            }
            nix_worker_protocol::STDERR_ERROR => {
                assert_eq!(string(input), "Error");
                integer(input);
                assert_eq!(string(input), "Error");
                let message = string(input);
                assert_eq!(integer(input), 0);
                assert_eq!(integer(input), 0);
                return Some(message);
            }
            frame => panic!("unexpected stderr frame {frame:x}"),
        }
    }
}

fn instantiate(name: &str, command: &str, dependency: Option<&str>) -> String {
    let dependency = dependency.map(|path| {
        let output = Command::new("nix-store").args(["-q", "--outputs", path]).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let output = String::from_utf8(output.stdout).unwrap();
        format!("dependency = builtins.appendContext \"{}\" {{ \"{path}\" = {{ outputs = [ \"out\" ]; }}; }};", output.trim())
    }).unwrap_or_default();
    let expression = format!(
        "derivation {{ name = \"reference-{name}\"; system = builtins.currentSystem; builder = \"/bin/sh\"; args = [ \"-c\" \"{command}\" ]; {dependency} }}"
    );
    let result = Command::new("nix-instantiate")
        .args(["--expr", &expression])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    String::from_utf8(result.stdout).unwrap().trim().to_owned()
}

#[test]
fn stock_daemon_direct_store_results() {
    assert!(
        std::env::var_os("TELCHAR_STORE_ROOT").is_some(),
        "run inside tests/canonical-store.sh"
    );
    for (scenario, operation, keep_going) in [
        ("independent", 46, false),
        ("shared", 46, false),
        ("duplicate", 46, false),
        ("specs", 46, false),
        ("valid", 46, false),
        ("failure", 46, false),
        ("failure", 46, true),
        ("dependency-failure", 46, false),
        ("dependency-failure", 46, true),
        ("independent", 9, false),
        ("failure", 9, false),
        ("failure", 9, true),
    ] {
        let name = format!("{scenario}-{operation}-{keep_going}");
        let leaf = instantiate(
            &format!("{name}-leaf"),
            if scenario == "dependency-failure" {
                "exit 7"
            } else {
                "printf leaf > $out"
            },
            None,
        );
        let first = instantiate(
            &format!("{name}-first"),
            if scenario == "failure" {
                "exit 7"
            } else {
                "printf first > $out"
            },
            if matches!(scenario, "shared" | "dependency-failure") {
                Some(&leaf)
            } else {
                None
            },
        );
        let second = instantiate(
            &format!("{name}-second"),
            "printf second > $out",
            if matches!(scenario, "shared" | "failure" | "dependency-failure") {
                Some(if scenario == "failure" { &first } else { &leaf })
            } else {
                None
            },
        );
        let unrelated = instantiate(
            &format!("{name}-unrelated"),
            "printf unrelated > $out",
            None,
        );
        let mut targets = vec![format!("{first}!out"), format!("{second}!out")];
        match scenario {
            "duplicate" => targets = vec![format!("{first}!out"); 2],
            "specs" => targets = vec![format!("{first}!out"), format!("{second}!*"), leaf.clone()],
            "failure" | "dependency-failure" => targets.push(format!("{unrelated}!out")),
            "valid" => {
                let built = Command::new("nix-store")
                    .args(["--realise", &leaf])
                    .output()
                    .unwrap();
                assert!(built.status.success(), "{built:?}");
                targets.insert(
                    0,
                    String::from_utf8(built.stdout).unwrap().trim().to_owned(),
                );
            }
            _ => {}
        }
        let (stream, peer) = UnixStream::pair().unwrap();
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(30)))
            .unwrap();
        let daemon = Command::new("nix-daemon")
            .arg("--stdio")
            .stdin(Stdio::from(OwnedFd::from(peer.try_clone().unwrap())))
            .stdout(Stdio::from(OwnedFd::from(peer)))
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut client = WorkerClient::connect(stream).unwrap();
        client
            .set_options(&WorkerOptions {
                keep_going,
                overrides: vec![(b"builders".to_vec(), vec![])],
                ..WorkerOptions::default()
            })
            .unwrap();
        let version = client.profile().version;
        let mut stream = client.into_inner();
        let mut request = Vec::new();
        nix_worker_protocol::write_worker_integer(&mut request, operation);
        nix_worker_protocol::write_worker_integer(&mut request, targets.len() as u64);
        for target in &targets {
            nix_worker_protocol::write_worker_byte_string(&mut request, target.as_bytes());
        }
        nix_worker_protocol::write_worker_integer(&mut request, 0);
        stream.write_all(&request).unwrap();
        stream.flush().unwrap();
        let error = terminal(&mut stream);
        let mut results = Vec::new();
        if error.is_none() {
            let count = integer(&mut stream);
            if operation == 9 {
                assert_eq!(count, 1);
            } else {
                for _ in 0..count {
                    let target = string(&mut stream);
                    let status = integer(&mut stream);
                    let message = string(&mut stream);
                    for _ in 0..4 {
                        integer(&mut stream);
                    }
                    if version >= nix_worker_protocol::WorkerVersion::new(1, 37) {
                        for _ in 0..2 {
                            if integer(&mut stream) == 1 {
                                integer(&mut stream);
                            }
                        }
                    }
                    for _ in 0..integer(&mut stream) {
                        string(&mut stream);
                        string(&mut stream);
                    }
                    results.push((target, status, message));
                }
            }
        }
        println!("REFERENCE {name}: requested={targets:?} results={results:?} error={error:?}");
        if operation == 46 {
            assert!(error.is_none(), "{name}: {error:?}");
            let statuses = results
                .iter()
                .map(|(_, status, _)| *status)
                .collect::<Vec<_>>();
            let expected =
                match scenario {
                    "dependency-failure" if keep_going => vec![10, 10, 0],
                    // Stock scheduling can finish an independent goal before a dependency failure.
                    "dependency-failure" => {
                        assert!(
                            results
                                .iter()
                                .any(|(target, status, _)| target == &targets[0] && *status == 10)
                        );
                        assert!(results.iter().all(|(target, status, _)| *status
                            == if target == &targets[2] { 0 } else { 10 }));
                        statuses.clone()
                    }
                    "failure" if keep_going => vec![3, 10, 0],
                    "failure" => vec![3],
                    "specs" => vec![0, 0, 2],
                    "valid" => vec![2, 0, 0],
                    _ => vec![0, 0],
                };
            assert_eq!(statuses, expected, "{name}");
            let positions = results
                .iter()
                .map(|(target, _, _)| {
                    targets
                        .iter()
                        .position(|requested| requested == target)
                        .unwrap()
                })
                .collect::<Vec<_>>();
            assert!(positions.windows(2).all(|pair| pair[0] <= pair[1]));
        } else if scenario == "failure" {
            let error = error.as_ref().expect("BuildPaths fails");
            assert!(
                error.starts_with("build of ") && error.ends_with(" failed"),
                "{error}"
            );
            assert!(error.contains(&first), "{error}");
            assert!(error.contains(&second), "{error}");
            assert_eq!(error.contains(&unrelated), !keep_going, "{error}");
        } else {
            assert!(error.is_none(), "{error:?}");
        }
        drop(stream);
        let output = daemon.wait_with_output().unwrap();
        assert!(output.status.success(), "{output:?}");
    }
}
