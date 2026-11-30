//! Tests stdio handshake contracts and failure boundaries, including serve stdio does not require database configuration.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use telchar_test_support::postgres::PostgresFixture;

#[test]
fn frontend_failure_has_trace_id() {
    let output = Command::new(env!("CARGO_BIN_EXE_telchar"))
        .arg("serve-stdio")
        .env("TELCHAR_IPC_SOCKET", "/nonexistent/telchar/daemon.sock")
        .env("TELCHAR_AUTHENTICATED_KEY", "SHA256:fixture")
        .output()
        .expect("stdio frontend runs");

    assert!(!output.status.success(), "frontend unexpectedly succeeded");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let failure = stderr
        .lines()
        .find(|line| line.contains("event=\"ipc.frontend.failed\""))
        .unwrap_or_else(|| panic!("frontend failure event missing: {stderr}"));
    assert!(
        failure.contains("trace_id=") && !failure.contains("trace_id=none"),
        "frontend failure has no trace ID: {failure}"
    );
}

#[test]
fn serve_stdio_does_not_require_database_configuration() {
    let fixture = Fixture::start("database-free");
    let output = fixture
        .nix_command()
        .env_remove("TELCHAR_DATABASE_URL")
        .args([
            "--extra-experimental-features",
            "nix-command",
            "--store",
            "ssh-ng://telchar-database-free-test",
            "store",
            "info",
        ])
        .output()
        .expect("pinned Nix client runs");

    assert!(output.status.success(), "pinned Nix failed: {output:?}");
    fixture.finish();
}

#[test]
fn pinned_nix_completes_worker_handshake_with_serve_stdio() {
    let fixture = Fixture::start("handshake");
    let output = fixture
        .nix_command()
        .args([
            "--extra-experimental-features",
            "nix-command",
            "--store",
            "ssh-ng://telchar-handshake-test",
            "store",
            "info",
        ])
        .output()
        .expect("pinned Nix client runs");

    assert!(output.status.success(), "pinned Nix failed: {output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Version: telchar"),
        "pinned client did not receive server handshake information: {stderr}"
    );
    fixture.finish();
}

#[test]
fn pinned_nix_reports_framed_error_after_set_options() {
    let fixture = Fixture::start("error");
    let output = fixture
        .nix_command()
        .args([
            "--extra-experimental-features",
            "nix-command",
            "--store",
            "ssh-ng://telchar-error-test",
            "path-info",
            "/nix/store/00000000000000000000000000000000-missing",
        ])
        .output()
        .expect("pinned Nix client runs");

    assert!(
        !output.status.success(),
        "request must receive framed rejection"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("QueryMissing store query failed"),
        "client did not decode worker error: {stderr}"
    );
    assert!(
        !stderr.contains("unexpected end-of-file"),
        "client received EOF instead of worker error: {stderr}"
    );
    let daemon_stderr = fixture.finish();
    let session_started = daemon_stderr
        .lines()
        .find(|line| line.contains("event=\"ipc.daemon.session_started\""))
        .unwrap_or_else(|| panic!("daemon session event missing: {daemon_stderr}"));
    assert!(
        session_started.contains("trace_id=") && !session_started.contains("trace_id=none"),
        "daemon session has no trace ID: {session_started}"
    );
}

struct Fixture {
    root: PathBuf,
    socket: PathBuf,
    daemon: Child,
    _database: PostgresFixture,
}

impl Fixture {
    fn start(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "telchar-stdio-{name}-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        fs::create_dir(&root).expect("test root creates");
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))
            .expect("test root permissions set");
        let ssh = root.join("ssh");
        fs::write(&ssh, "#!/bin/sh\nexec \"$TELCHAR_STDIO_BIN\" serve-stdio\n")
            .expect("SSH shim writes");
        fs::set_permissions(&ssh, fs::Permissions::from_mode(0o700))
            .expect("SSH shim is executable");
        let socket = root.join("daemon.sock");
        let config = root.join("telchar.toml");
        fs::write(
            &config,
            "route_trivial_local = false\n[backends.local]\nname = \"local\"\nsystem = \"x86_64-linux\"\nmaximum_concurrent_builds = 1\n",
        )
        .expect("daemon configuration writes");
        let database = PostgresFixture::start();
        telchar::persistence::migrate(database.url()).expect("fixture database migrates");
        let mut daemon = Command::new(env!("CARGO_BIN_EXE_telchar"))
            .env("TELCHAR_CONFIG", config)
            .env("TELCHAR_DATABASE_URL", database.url())
            .env("TELCHAR_GATEWAY_STORE_URI", "unix:///run/nix-daemon.sock")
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
        wait_for_socket(&socket, &mut daemon);
        Self {
            root,
            socket,
            daemon,
            _database: database,
        }
    }

    fn nix_command(&self) -> Command {
        let path = format!(
            "{}:{}",
            self.root.display(),
            std::env::var("PATH").expect("PATH exists")
        );
        let mut command = Command::new(reference_nix());
        command
            .env("PATH", path)
            .env("TELCHAR_CONFIG", self.root.join("telchar.toml"))
            .env("TELCHAR_STDIO_BIN", env!("CARGO_BIN_EXE_telchar"))
            .env("TELCHAR_IPC_SOCKET", &self.socket)
            .env("TELCHAR_AUTHENTICATED_KEY", "SHA256:fixture");
        command
    }

    fn finish(mut self) -> String {
        self.daemon.kill().expect("daemon stops");
        let output = self.daemon.wait_with_output().expect("daemon exits");
        let _ = fs::remove_dir_all(self.root);
        assert!(
            output.status.code().is_none(),
            "daemon exited before fixture cleanup: {output:?}"
        );
        String::from_utf8(output.stderr).expect("daemon stderr is UTF-8")
    }
}

fn wait_for_socket(path: &Path, daemon: &mut Child) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while !path.exists() {
        let status = daemon.try_wait().expect("daemon status");
        if Instant::now() >= deadline || status.is_some() {
            let _ = daemon.kill();
            daemon.wait().expect("daemon exits");
            let mut diagnostics = String::new();
            std::io::Read::read_to_string(daemon.stderr.as_mut().unwrap(), &mut diagnostics)
                .unwrap();
            panic!("daemon did not bind: {status:?}: {diagnostics}");
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn reference_nix() -> PathBuf {
    std::env::var_os("TELCHAR_NIX_BIN")
        .map(PathBuf::from)
        .expect("TELCHAR_NIX_BIN identifies the flake-pinned Nix client")
}

fn unique_suffix() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time after Unix epoch")
        .as_nanos()
}
