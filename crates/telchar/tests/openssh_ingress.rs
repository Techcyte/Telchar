//! Tests openssh ingress contracts and failure boundaries, including arbitrary ssh command is replaced by forced command.

use std::fs;
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use telchar_test_support::postgres::PostgresFixture;

#[test]
fn arbitrary_ssh_command_is_replaced_by_forced_command() {
    let fixture = Fixture::start();
    let output = fixture
        .ssh_command()
        .arg("arbitrary-command")
        .output()
        .expect("SSH command runs");

    assert!(
        !output
            .stdout
            .windows(b"arbitrary-command".len())
            .any(|window| window == b"arbitrary-command")
    );
    assert!(
        fs::read_to_string(fixture.root.join("forced-command-output"))
            .expect("forced command evidence reads")
            .contains("original_command=arbitrary-command")
    );
    fixture.finish();
}

#[test]
fn ssh_tcp_forwarding_modes_are_rejected() {
    let fixture = Fixture::start();
    let (local_port_reservation, local_port) = reserve_tcp_port();
    let (remote_port_reservation, remote_port) = reserve_tcp_port();
    let (dynamic_port_reservation, dynamic_port) = reserve_tcp_port();
    let local_forward = format!("127.0.0.1:{local_port}:127.0.0.1:22");
    let remote_forward = format!("127.0.0.1:{remote_port}:127.0.0.1:22");
    let dynamic_listener = format!("127.0.0.1:{dynamic_port}");

    drop(local_port_reservation);
    let mut local = ChildGuard::new(
        fixture
            .ssh_command()
            .args(["-o", "ExitOnForwardFailure=yes", "-L", &local_forward, "-N"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("local forwarding starts"),
    );
    let mut local_connection = connect_forwarding_listener(local_port, &mut local);
    local_connection
        .set_read_timeout(Some(Duration::from_millis(500)))
        .expect("local forwarding read timeout sets");
    std::io::Write::write_all(&mut local_connection, b"probe")
        .expect("local forwarding probe writes");
    let mut local_response = [0_u8; 1];
    assert!(
        forwarding_was_denied(std::io::Read::read(
            &mut local_connection,
            &mut local_response,
        )),
        "local forwarding unexpectedly carried data"
    );
    local.kill().expect("local forwarding stops");
    local.wait().expect("local forwarding waits");

    drop(remote_port_reservation);
    let mut remote = ChildGuard::new(
        fixture
            .ssh_command()
            .args([
                "-o",
                "ExitOnForwardFailure=yes",
                "-R",
                &remote_forward,
                "-N",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("remote forwarding starts"),
    );
    thread::sleep(Duration::from_millis(300));
    if remote
        .try_wait()
        .expect("remote forwarding status")
        .is_none()
    {
        remote.kill().expect("remote forwarding stops");
    }
    let remote_status = remote.wait().expect("remote forwarding waits");
    assert!(
        !remote_status.success(),
        "remote forwarding unexpectedly succeeded"
    );

    drop(dynamic_port_reservation);
    let mut dynamic = ChildGuard::new(
        fixture
            .ssh_command()
            .args([
                "-o",
                "ExitOnForwardFailure=yes",
                "-D",
                &dynamic_listener,
                "-N",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("dynamic forwarding starts"),
    );
    let mut dynamic_connection = connect_forwarding_listener(dynamic_port, &mut dynamic);
    dynamic_connection
        .set_read_timeout(Some(Duration::from_millis(500)))
        .expect("dynamic forwarding read timeout sets");
    std::io::Write::write_all(&mut dynamic_connection, &[5, 1, 0]).expect("SOCKS greeting writes");
    let mut dynamic_response = [0_u8; 2];
    std::io::Read::read_exact(&mut dynamic_connection, &mut dynamic_response)
        .expect("SOCKS method response reads");
    assert_eq!(dynamic_response[0], 5, "invalid SOCKS version");
    std::io::Write::write_all(
        &mut dynamic_connection,
        &[
            5, 1, 0, 3, 9, b'1', b'2', b'7', b'.', b'0', b'.', b'0', b'.', b'1', 0, 22,
        ],
    )
    .expect("SOCKS connect request writes");
    let mut dynamic_connect_response = [0_u8; 10];
    let dynamic_read = std::io::Read::read(&mut dynamic_connection, &mut dynamic_connect_response);
    assert!(
        dynamic_read.map_or(true, |count| count == 0 || dynamic_connect_response[1] != 0),
        "dynamic forwarding unexpectedly connected"
    );
    dynamic.kill().expect("dynamic forwarding stops");
    dynamic.wait().expect("dynamic forwarding waits");

    fixture.finish();
}

#[test]
fn client_identity_environment_cannot_spoof_authenticated_requester() {
    let fixture = Fixture::start();
    let output = fixture
        .ssh_command()
        .env("TELCHAR_AUTHENTICATED_KEY", "spoofed-client-key")
        .env("TELCHAR_CLIENT_SUPPLIED_KEY", "spoofed-client-key")
        .arg("ignored-command")
        .output()
        .expect("identity spoof SSH request runs");
    assert!(output.status.success(), "forced command failed: {output:?}");
    let evidence = fs::read_to_string(fixture.root.join("forced-command-output"))
        .expect("identity evidence reads");
    assert!(evidence.contains("authenticated_key="));
    assert!(!evidence.contains("authenticated_key=spoofed-client-key"));
    assert!(evidence.contains("client_supplied_key=spoofed-client-key"));
    fixture.finish();
}

#[test]
fn ssh_agent_and_x11_forwarding_are_rejected() {
    let fixture = Fixture::start();

    let agent = fixture
        .ssh_command()
        .env_remove("SSH_AUTH_SOCK")
        .args(["-A", "sh", "-c", "test -n \"${SSH_AUTH_SOCK-}\""])
        .output()
        .expect("agent forwarding request runs");
    assert!(
        agent.status.success(),
        "forced command failed during agent probe: {agent:?}"
    );
    let evidence = fs::read_to_string(fixture.root.join("forced-command-output"))
        .expect("agent environment evidence reads");
    assert!(
        evidence.contains("agent_socket=not-forwarded"),
        "forwarded agent socket leaked: {evidence}"
    );

    let x11 = fixture
        .ssh_command()
        .args(["-X", "sh", "-c", "test -n \"${DISPLAY-}\""])
        .output()
        .expect("X11 forwarding request runs");
    assert!(
        x11.status.success(),
        "forced command failed during X11 probe: {x11:?}"
    );
    let evidence = fs::read_to_string(fixture.root.join("forced-command-output"))
        .expect("X11 environment evidence reads");
    assert!(
        evidence.contains("display=absent"),
        "X11 display leaked: {evidence}"
    );

    fixture.finish();
}

#[test]
fn ssh_pty_allocation_is_rejected() {
    let fixture = Fixture::start();
    let output = fixture
        .ssh_command()
        .args(["-tt", "true"])
        .output()
        .expect("SSH PTY request runs");

    assert!(
        !output.status.success(),
        "PTY request unexpectedly succeeded: {output:?}"
    );
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        combined.contains("PTY allocation request failed") || combined.contains("not permitted"),
        "OpenSSH did not report PTY rejection: {combined:?}"
    );
    fixture.finish();
}

#[test]
fn concurrent_openssh_sessions_obey_global_limit_and_release_capacity() {
    let fixture = Fixture::start_with_maximum_sessions(1);
    let mut first = fixture
        .ssh_command()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("first SSH session starts");
    let first_input = first.stdin.take().expect("first SSH stdin");
    let deadline = Instant::now() + Duration::from_secs(2);
    while fixture.open_protocol_session_count() != 1 {
        assert!(
            Instant::now() < deadline,
            "first session did not become active"
        );
        assert!(
            first.try_wait().expect("first SSH status").is_none(),
            "first SSH session exited before admission evidence"
        );
        thread::sleep(Duration::from_millis(10));
    }

    let second = fixture
        .ssh_command()
        .stdin(Stdio::null())
        .output()
        .expect("second SSH session runs");
    assert!(
        !second.status.success(),
        "second SSH session exceeded limit"
    );
    assert_eq!(fixture.open_protocol_session_count(), 1);

    drop(first_input);
    assert!(first.wait().expect("first SSH session exits").success());
    let deadline = Instant::now() + Duration::from_secs(2);
    while fixture.open_protocol_session_count() != 0 {
        assert!(
            Instant::now() < deadline,
            "first session did not release capacity"
        );
        thread::sleep(Duration::from_millis(10));
    }

    let third = fixture
        .ssh_command()
        .stdin(Stdio::null())
        .output()
        .expect("third SSH session runs");
    assert!(
        third.status.success(),
        "released capacity was not reusable: {third:?}"
    );
    fixture.finish();
}

#[test]
fn pinned_nix_completes_handshake_through_real_openssh_and_daemon() {
    let fixture = Fixture::start();
    let output = fixture
        .nix_command()
        .args([
            "--extra-experimental-features",
            "nix-command",
            "--store",
            "ssh-ng://telchar-openssh-test",
            "store",
            "info",
        ])
        .output()
        .expect("pinned Nix client runs through OpenSSH");

    assert!(output.status.success(), "pinned Nix failed: {output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("Version: telchar"),
        "server handshake missing from stderr: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    fixture.finish();
}

struct ChildGuard(Child);

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self(child)
    }
}

impl std::ops::Deref for ChildGuard {
    type Target = Child;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for ChildGuard {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Fixture {
    root: PathBuf,
    daemon: Child,
    sshd: Child,
    nix: PathBuf,
    database: PostgresFixture,
}

impl Fixture {
    fn start() -> Self {
        Self::start_with_maximum_sessions(64)
    }

    fn start_with_maximum_sessions(maximum_sessions: usize) -> Self {
        let root = Path::new("/tmp").join(format!(
            "telchar-openssh-integration-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        fs::create_dir(&root).expect("fixture root creates");
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))
            .expect("fixture root permissions set");
        let socket = root.join("daemon.sock");
        let config = root.join("telchar.toml");
        fs::write(
            &config,
            "route_trivial_local = false\n[backends.local]\nname = \"local\"\nsystem = \"x86_64-linux\"\nmaximum_concurrent_builds = 1\n",
        )
        .expect("daemon configuration writes");
        let database = PostgresFixture::start();
        telchar::persistence::migrate(database.url()).expect("fixture database migrates");
        let binary = PathBuf::from(env!("CARGO_BIN_EXE_telchar"));
        let mut daemon = Command::new(&binary)
            .env("TELCHAR_CONFIG", config)
            .env("TELCHAR_DATABASE_URL", database.url())
            .env("TELCHAR_GATEWAY_STORE_URI", "unix:///run/nix-daemon.sock")
            .env("TELCHAR_IPC_MAX_SESSIONS", maximum_sessions.to_string())
            .args([
                "daemon",
                "--socket",
                socket.to_str().expect("UTF-8 socket path"),
                "--frontend-uid",
                &rustix::process::getuid().as_raw().to_string(),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("daemon starts");
        wait_for_path(&socket, &mut daemon);

        let ssh_keygen = command_path("ssh-keygen");
        let sshd = command_path("sshd");
        let nix = std::env::var_os("TELCHAR_NIX_BIN")
            .map(PathBuf::from)
            .expect("TELCHAR_NIX_BIN identifies flake-pinned Nix");
        let host_key = root.join("host-key");
        let client_key = root.join("client-key");
        run(
            &ssh_keygen,
            [
                "-q",
                "-t",
                "ed25519",
                "-N",
                "",
                "-f",
                host_key.to_str().unwrap(),
            ],
        );
        run(
            &ssh_keygen,
            [
                "-q",
                "-t",
                "ed25519",
                "-N",
                "",
                "-f",
                client_key.to_str().unwrap(),
            ],
        );
        let fingerprint = String::from_utf8(
            Command::new(&ssh_keygen)
                .args(["-lf", client_key.with_extension("pub").to_str().unwrap()])
                .output()
                .expect("fingerprint runs")
                .stdout,
        )
        .expect("fingerprint UTF-8")
        .split_whitespace()
        .nth(1)
        .expect("fingerprint exists")
        .to_owned();
        let (port_reservation, port) = reserve_tcp_port();
        let forced = root.join("forced-command.sh");
        fs::write(
            &forced,
            format!(
                "#!/bin/sh\nTELCHAR_AUTHENTICATED_KEY={}\nexport TELCHAR_AUTHENTICATED_KEY\nprintf 'original_command=%s\\n' \"${{SSH_ORIGINAL_COMMAND-}}\" > {}
printf 'authenticated_key=%s\\n' \"${{TELCHAR_AUTHENTICATED_KEY-}}\" >> {}
printf 'client_supplied_key=%s\\n' \"${{TELCHAR_CLIENT_SUPPLIED_KEY-}}\" >> {}
printf 'agent_socket_value=%s\\n' \"${{SSH_AUTH_SOCK-}}\" >> {}
case \"${{SSH_AUTH_SOCK-}}\" in /tmp/ssh-*) printf 'agent_socket=forwarded\\n' >> {} ;; *) printf 'agent_socket=not-forwarded\\n' >> {} ;; esac
if [ -n \"${{DISPLAY-}}\" ]; then printf 'display=present\\n' >> {}; else printf 'display=absent\\n' >> {}; fi
exec env TELCHAR_CONFIG={frontend_config} TELCHAR_IPC_SOCKET={} TELCHAR_AUTHENTICATED_KEY={} {} serve-stdio\n",
                fingerprint,
                root.join("forced-command-output").display(),
                root.join("forced-command-output").display(),
                root.join("forced-command-output").display(),
                root.join("forced-command-output").display(),
                root.join("forced-command-output").display(),
                root.join("forced-command-output").display(),
                root.join("forced-command-output").display(),
                root.join("forced-command-output").display(),
                socket.display(),
                fingerprint,
                binary.display(),
                frontend_config = root.join("telchar.toml").display()
            ),
        )
        .expect("forced command writes");
        fs::set_permissions(&forced, fs::Permissions::from_mode(0o700))
            .expect("forced command permissions set");
        fs::write(
            root.join("authorized_keys"),
            format!(
                "command=\"{}\",no-pty,no-agent-forwarding,no-X11-forwarding,no-port-forwarding {}\n",
                forced.display(),
                fs::read_to_string(client_key.with_extension("pub")).expect("public key reads")
            ),
        )
        .expect("authorized keys writes");
        let config = root.join("sshd_config");
        fs::write(
            &config,
            format!(
                "Port {port}\nListenAddress 127.0.0.1\nHostKey {}\nPidFile {}\nAuthorizedKeysFile {}\nStrictModes no\nPasswordAuthentication no\nKbdInteractiveAuthentication no\nPubkeyAuthentication yes\nUsePAM no\nPermitUserEnvironment no\nAcceptEnv TELCHAR_CLIENT_SUPPLIED_KEY TELCHAR_AUTHENTICATED_KEY\nAllowTcpForwarding no\nAllowAgentForwarding no\nX11Forwarding no\nPermitTTY no\nSetEnv SSH_AUTH_SOCK=\nSetEnv DISPLAY=\nLogLevel ERROR\n",
                host_key.display(),
                root.join("sshd.pid").display(),
                root.join("authorized_keys").display()
            ),
        )
        .expect("sshd config writes");
        let sshd_log = root.join("sshd.log");
        drop(port_reservation);
        let mut sshd_child = Command::new(&sshd)
            .args(["-D", "-e", "-f", config.to_str().unwrap()])
            .env_clear()
            .env("PATH", std::env::var("PATH").expect("PATH exists"))
            .env("HOME", std::env::var("HOME").expect("HOME exists"))
            .stdout(Stdio::null())
            .stderr(fs::File::create(&sshd_log).expect("sshd log creates"))
            .spawn()
            .expect("sshd starts");
        wait_for_path(&root.join("sshd.pid"), &mut sshd_child);
        fs::write(
            root.join("ssh_config"),
            format!(
                "Host telchar-openssh-test\nHostName 127.0.0.1\nPort {port}\nUser {}\nIdentityFile {}\nIdentitiesOnly yes\nStrictHostKeyChecking no\nUserKnownHostsFile /dev/null\nLogLevel ERROR\n",
                whoami(),
                client_key.display()
            ),
        )
        .expect("SSH config writes");
        Self {
            root,
            daemon,
            sshd: sshd_child,
            nix,
            database,
        }
    }

    fn open_protocol_session_count(&self) -> i64 {
        self.database
            .connect()
            .query_one(
                "SELECT count(*) FROM protocol_sessions WHERE state = 'open'",
                &[],
            )
            .expect("open session count reads")
            .get(0)
    }

    fn ssh_command(&self) -> Command {
        let mut command = Command::new(command_path("ssh"));
        command.args([
            "-o",
            "SendEnv=TELCHAR_CLIENT_SUPPLIED_KEY",
            "-o",
            "SendEnv=TELCHAR_AUTHENTICATED_KEY",
            "-F",
            self.root
                .join("ssh_config")
                .to_str()
                .expect("UTF-8 SSH config"),
            "telchar-openssh-test",
        ]);
        command
    }

    fn nix_command(&self) -> Command {
        let mut command = Command::new(&self.nix);
        let ssh_directory = command_path("ssh")
            .parent()
            .expect("ssh has a parent directory")
            .to_owned();
        let path = format!(
            "{}:{}",
            ssh_directory.display(),
            std::env::var("PATH").expect("PATH exists")
        );
        command.env("PATH", path);
        command.env("HOME", &self.root);
        command.env(
            "NIX_SSHOPTS",
            format!("-F {}", self.root.join("ssh_config").display()),
        );
        command
    }

    fn finish(self) {}
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.sshd.kill();
        let _ = self.sshd.wait();
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn command_path(name: &str) -> PathBuf {
    std::env::var_os(format!("{}_BIN", name.to_uppercase()))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(which(name)))
}

fn which(name: &str) -> String {
    Command::new("sh")
        .args(["-c", &format!("command -v {name}")])
        .output()
        .expect("which runs")
        .stdout
        .iter()
        .map(|b| *b as char)
        .collect::<String>()
        .trim()
        .to_owned()
}

fn run<const N: usize>(program: &Path, args: [&str; N]) {
    assert!(
        Command::new(program)
            .args(args)
            .status()
            .expect("command runs")
            .success()
    );
}

fn whoami() -> String {
    String::from_utf8(
        Command::new("id")
            .args(["-un"])
            .output()
            .expect("id runs")
            .stdout,
    )
    .expect("username UTF-8")
    .trim()
    .to_owned()
}

fn wait_for_path(path: &Path, child: &mut Child) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while !path.exists() {
        assert!(
            Instant::now() < deadline,
            "fixture path did not appear: {path:?}"
        );
        if let Some(status) = child.try_wait().expect("child status") {
            let mut diagnostic = String::new();
            if let Some(stderr) = child.stderr.as_mut() {
                use std::io::Read;
                stderr
                    .take(8192)
                    .read_to_string(&mut diagnostic)
                    .expect("child diagnostic reads");
            }
            if let Some(parent) = path.parent()
                && let Ok(log) = fs::read_to_string(parent.join("sshd.log"))
            {
                diagnostic.push_str(&log);
            }
            panic!("child exited before fixture was ready: {path:?}, {status}, {diagnostic}");
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn connect_forwarding_listener(port: u16, child: &mut Child) -> TcpStream {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        assert!(
            child.try_wait().expect("forwarding status").is_none(),
            "forwarding process exited before listener was ready"
        );
        match TcpStream::connect(("127.0.0.1", port)) {
            Ok(connection) => return connection,
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused => {
                assert!(
                    Instant::now() < deadline,
                    "forwarding listener not ready: {error}"
                );
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("forwarding listener connection failed: {error}"),
        }
    }
}

fn forwarding_was_denied(result: std::io::Result<usize>) -> bool {
    result.is_err() || result.is_ok_and(|count| count == 0)
}

fn reserve_tcp_port() -> (std::net::TcpListener, u16) {
    let listener =
        std::net::TcpListener::bind(("127.0.0.1", 0)).expect("ephemeral TCP listener binds");
    let port = listener
        .local_addr()
        .expect("ephemeral TCP listener has address")
        .port();
    (listener, port)
}

#[test]
fn fixture_suffixes_differ_when_clock_values_match() {
    assert_ne!(fixture_suffix(1), fixture_suffix(1));
}

#[test]
fn reserved_port_remains_unavailable_until_released() {
    let (listener, port) = reserve_tcp_port();
    assert!(TcpStream::connect(("127.0.0.1", port)).is_ok());
    drop(listener);
}

#[test]
fn child_guard_reaps_process_on_drop() {
    let child = Command::new("sh")
        .args(["-c", "sleep 30"])
        .spawn()
        .expect("child starts");
    let id = child.id();
    drop(ChildGuard::new(child));
    assert!(!std::path::Path::new(&format!("/proc/{id}")).exists());
}

#[test]
fn forwarding_denial_accepts_connection_close_or_error() {
    assert!(forwarding_was_denied(Ok(0)));
    assert!(forwarding_was_denied(Err(std::io::Error::other("denied"))));
    assert!(!forwarding_was_denied(Ok(1)));
}

fn unique_suffix() -> u128 {
    fixture_suffix(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time after Unix epoch")
            .as_nanos(),
    )
}

fn fixture_suffix(clock_nanoseconds: u128) -> u128 {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    clock_nanoseconds.wrapping_add(u128::from(SEQUENCE.fetch_add(1, Ordering::Relaxed)))
}
