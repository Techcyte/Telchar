//! Tests bounded post-build hook command execution without shell interpolation.

use std::fs;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use telchar::service::post_build_hook::PostBuildHook;

#[test]
fn configuration_accepts_post_build_hook_and_rejects_cache_section() {
    use telchar::service::config::ServiceConfig;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("telchar.toml");
    let section = "executable = \"/bin/sh\"\narguments = [\"-c\", \"cat >/dev/null\"]\ntimeout_seconds = 5\nmaximum_input_bytes = 1024\n";
    fs::write(
        &path,
        format!("route_trivial_local = false\n[post_build_hook]\n{section}"),
    )
    .unwrap();
    let config = ServiceConfig::load_from_default(&path).unwrap();
    config
        .post_build_hook()
        .unwrap()
        .run(&["/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-one".into()])
        .unwrap();
    fs::write(
        &path,
        format!("route_trivial_local = false\n[post_build_hook]\n{section}[cache_publication]\n{section}"),
    )
    .unwrap();
    assert!(ServiceConfig::load_from_default(&path).is_err());
}

#[test]
fn hook_delivery_configuration_validates_worker_and_retry_bounds() {
    use telchar::service::config::ServiceConfig;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("telchar.toml");
    fs::write(&path, "route_trivial_local = false\n[post_build_hook]\nexecutable = \"/bin/true\"\nconcurrency = 2\nmaximum_attempts = 4\nmaximum_age_seconds = 600\ninitial_backoff_seconds = 2\nmaximum_backoff_seconds = 30\n").unwrap();
    let config = ServiceConfig::load_from_default(&path).unwrap();
    let policy = config.hook_delivery_policy();
    assert_eq!(policy.concurrency, 2);
    assert_eq!(policy.maximum_attempts, 4);
    assert_eq!(policy.maximum_age, Duration::from_secs(600));
    assert_eq!(policy.initial_backoff, Duration::from_secs(2));
    assert_eq!(policy.maximum_backoff, Duration::from_secs(30));
    for setting in [
        "concurrency = 0",
        "maximum_attempts = 0",
        "maximum_age_seconds = 0",
        "initial_backoff_seconds = 0",
        "maximum_backoff_seconds = 1",
    ] {
        fs::write(
            &path,
            format!("route_trivial_local = false\n[post_build_hook]\nexecutable = \"/bin/true\"\n{setting}\n"),
        )
        .unwrap();
        assert!(
            ServiceConfig::load_from_default(&path).is_err(),
            "{setting}"
        );
    }
}

#[test]
fn publication_wait_configuration_accepts_policy_and_rejects_invalid_bounds() {
    use telchar::service::config::ServiceConfig;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("telchar.toml");
    for settings in [
        "wait = true\nwait_timeout_seconds = 5\non_failure = \"warn\"",
        "wait = false\non_failure = \"fail\"",
    ] {
        fs::write(
            &path,
            format!("route_trivial_local = false\n[post_build_hook]\nexecutable = \"/bin/true\"\n{settings}\n"),
        )
        .unwrap();
        assert!(
            ServiceConfig::load_from_default(&path).is_ok(),
            "{settings}"
        );
    }
    for settings in ["wait_timeout_seconds = 0", "on_failure = \"ignore\""] {
        fs::write(
            &path,
            format!("route_trivial_local = false\n[post_build_hook]\nexecutable = \"/bin/true\"\n{settings}\n"),
        )
        .unwrap();
        assert!(
            ServiceConfig::load_from_default(&path).is_err(),
            "{settings}"
        );
    }
}

#[derive(Clone, Default)]
struct LogOutput(Arc<Mutex<Vec<u8>>>);

impl Write for LogOutput {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn publisher_reports_output_counts_without_private_contents_at_debug() {
    let name = "publisher_reports_output_counts_without_private_contents_at_debug";
    if !telchar_test_support::process::is_child(name) {
        telchar_test_support::process::assert_success(&mut telchar_test_support::process::command(
            name,
        ));
        return;
    }
    let output = LogOutput::default();
    let writer = output.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .without_time()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let publisher = PostBuildHook::new(
        "/bin/sh", ["-c", "cat >/dev/null; printf stdout-marker; printf stderr-marker >&2; head -c 131072 /dev/zero; head -c 131072 /dev/zero >&2"],
        Duration::from_secs(5), 1024,
    ).unwrap();
    tracing::subscriber::set_global_default(subscriber).unwrap();
    publisher
        .run(&["/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-one".into()])
        .unwrap();
    let bytes = output.0.lock().unwrap();
    let logs = String::from_utf8_lossy(&bytes);
    assert!(!logs.contains("stdout-marker"), "{logs}");
    assert!(!logs.contains("stderr-marker"), "{logs}");
    assert!(logs.contains("captured_bytes=4096"), "{logs}");
    assert!(logs.contains("post_build_hook.output"), "{logs}");
    assert!(logs.contains("truncated=true"), "{logs}");
    assert!(bytes.len() < 70000, "diagnostic output is bounded");
}

#[test]
fn publisher_timeout_bounds_a_command_that_does_not_read_input() {
    let publisher = PostBuildHook::new(
        "/bin/sh",
        [
            "-c",
            "while :; do printf diagnostic; printf diagnostic >&2; done",
        ],
        Duration::from_millis(100),
        131072,
    )
    .unwrap();
    let started = std::time::Instant::now();
    assert!(publisher.run(&["x".repeat(100000)]).is_err());
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[test]
fn publisher_passes_validated_outputs_through_stdin() {
    let root = tempfile::tempdir().expect("fixture creates");
    let input = root.path().join("input");
    let publisher = PostBuildHook::new(
        "/bin/sh",
        ["-c", &format!("cat > '{}'", input.display())],
        Duration::from_secs(5),
        1024,
    )
    .expect("publisher config validates");

    publisher
        .run(&[
            "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-one".to_owned(),
            "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-two".to_owned(),
        ])
        .expect("hook delivery succeeds");

    assert_eq!(
        fs::read_to_string(input).expect("publisher input reads"),
        "[\"/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-one\",\"/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-two\"]\n"
    );
}

#[test]
fn publisher_rejects_relative_executable_and_bounds_diagnostics() {
    assert!(
        PostBuildHook::new(
            "publisher",
            std::iter::empty::<&str>(),
            Duration::from_secs(1),
            1024,
        )
        .is_err()
    );
    let publisher = PostBuildHook::new(
        "/bin/sh",
        ["-c", "printf '%02048d' 0 >&2; exit 1"],
        Duration::from_secs(1),
        64,
    )
    .expect("publisher config validates");

    let error = publisher
        .run(&["/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-one".to_owned()])
        .expect_err("publisher failure reports");

    assert_eq!(error.to_string(), "post-build hook command failed");
}

#[test]
fn hook_failure_terminates_descendants_before_returning() {
    for timeout in [true, false] {
        let root = tempfile::tempdir().unwrap();
        let started = root.path().join("descendant-started");
        let marker = root.path().join("late-side-effect");
        let command = format!(
            "cat >/dev/null; (touch \"$1\"; sleep 0.6; touch \"$2\") & while [ ! -e \"$1\" ]; do sleep 0.01; done; {}",
            if timeout { "wait" } else { "exit 7" },
        );
        let hook = PostBuildHook::new(
            "/bin/sh",
            [
                "-c",
                &command,
                "hook",
                started.to_str().unwrap(),
                marker.to_str().unwrap(),
            ],
            Duration::from_millis(200),
            1024,
        )
        .unwrap();
        assert!(hook.run(&["output".into()]).is_err());
        assert!(started.exists(), "descendant must exist before failure");
        std::thread::sleep(Duration::from_millis(800));
        assert!(
            !marker.exists(),
            "descendant survived {}",
            if timeout { "timeout" } else { "nonzero exit" }
        );
    }
}
