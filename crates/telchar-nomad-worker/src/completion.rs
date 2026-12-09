use std::collections::BTreeMap;
use std::io::{self, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use telchar::service::config::{CompletionFailurePolicy, NomadCompletionHook};

pub(crate) struct CompletionHook {
    pub configuration: NomadCompletionHook,
    pub environment: BTreeMap<String, String>,
    pub execution: serde_json::Value,
    pub deadline: Instant,
}

impl CompletionHook {
    pub fn run(&self, context: &[u8], connection_deadline: Instant) -> io::Result<()> {
        let deadline = Instant::now()
            .checked_add(Duration::from_secs(self.configuration.timeout_seconds))
            .ok_or_else(|| io::Error::other("worker completion deadline is invalid"))?
            .min(self.deadline)
            .min(connection_deadline);
        let result = run_command(
            &self.configuration.command,
            &self.environment,
            context,
            deadline,
        );
        if let Err(error) = &result {
            tracing::warn!(event = "worker.completion.failed", reason = %error,
                policy = ?self.configuration.failure_policy);
        }
        match self.configuration.failure_policy {
            CompletionFailurePolicy::Continue => Ok(()),
            CompletionFailurePolicy::Fail => result,
        }
    }
}

fn run_command(
    arguments: &[String],
    environment: &BTreeMap<String, String>,
    context: &[u8],
    deadline: Instant,
) -> io::Result<()> {
    if Instant::now() >= deadline {
        return Err(io::Error::other("worker completion timed out"));
    }
    let (mut input, child_input) =
        UnixStream::pair().map_err(|_| io::Error::other("worker completion input setup failed"))?;
    input
        .set_nonblocking(true)
        .map_err(|_| io::Error::other("worker completion input setup failed"))?;
    let mut child = Command::new(&arguments[0])
        .args(&arguments[1..])
        .env_clear()
        .envs(environment)
        .stdin(Stdio::from(OwnedFd::from(child_input)))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|_| io::Error::other("worker completion spawn failed"))?;
    let result = (|| {
        let mut written = 0;
        let mut closed = false;
        loop {
            if Instant::now() >= deadline {
                return Err(io::Error::other("worker completion timed out"));
            }
            if written < context.len() {
                match input.write(&context[written..]) {
                    Ok(0) => return Err(io::Error::other("worker completion input failed")),
                    Ok(count) => written += count,
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                        ) => {}
                    Err(_) => return Err(io::Error::other("worker completion input failed")),
                }
            } else if !closed {
                input
                    .shutdown(std::net::Shutdown::Write)
                    .map_err(|_| io::Error::other("worker completion input failed"))?;
                closed = true;
            }
            if let Some(status) = child
                .try_wait()
                .map_err(|_| io::Error::other("worker completion wait failed"))?
            {
                return if !status.success() {
                    Err(io::Error::other(match status.code() {
                        Some(code) => format!("worker completion exited with status {code}"),
                        None => "worker completion terminated by signal".to_owned(),
                    }))
                } else if written != context.len() {
                    Err(io::Error::other("worker completion input incomplete"))
                } else {
                    Ok(())
                };
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    })();
    // The command owns its process group, including any helper subprocesses.
    if let Some(pid) = rustix::process::Pid::from_raw(child.id() as i32) {
        let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
    }
    child
        .wait()
        .map_err(|_| io::Error::other("worker completion cleanup failed"))?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_receives_stdin_and_only_explicit_environment() {
        let root = tempfile::tempdir().unwrap();
        let capture = root.path().join("context");
        let arguments = vec![
            "/bin/sh".into(),
            "-c".into(),
            "test \"$HOOK_VALUE\" = allocation-one && test -z \"$HOME\" && cat > \"$CAPTURE\""
                .into(),
        ];
        let environment = BTreeMap::from([
            ("PATH".into(), std::env::var("PATH").unwrap()),
            ("HOOK_VALUE".into(), "allocation-one".into()),
            ("CAPTURE".into(), capture.to_str().unwrap().into()),
        ]);
        run_command(
            &arguments,
            &environment,
            b"{\"version\":1}",
            Instant::now() + Duration::from_secs(2),
        )
        .unwrap();
        assert_eq!(std::fs::read(capture).unwrap(), b"{\"version\":1}");
    }

    #[test]
    fn command_timeout_bounds_blocked_stdin_and_kills_descendants() {
        let root = tempfile::tempdir().unwrap();
        let marker = root.path().join("descendant");
        let command = vec![
            "/bin/sh".into(),
            "-c".into(),
            format!("(sleep 0.3; touch '{}') & sleep 30", marker.display()),
        ];
        let started = Instant::now();
        let error = run_command(
            &command,
            &BTreeMap::from([("PATH".into(), std::env::var("PATH").unwrap())]),
            &vec![b'x'; 1024 * 1024],
            started + Duration::from_millis(100),
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "worker completion timed out");
        assert!(started.elapsed() < Duration::from_secs(2));
        std::thread::sleep(Duration::from_millis(400));
        assert!(!marker.exists());
    }

    #[test]
    fn failure_policy_controls_export_permission_without_command_output() {
        for policy in [
            CompletionFailurePolicy::Continue,
            CompletionFailurePolicy::Fail,
        ] {
            let hook = CompletionHook {
                configuration: NomadCompletionHook {
                    command: vec![
                        "/bin/sh".into(),
                        "-c".into(),
                        "echo secret >&2; exit 7".into(),
                    ],
                    timeout_seconds: 1,
                    failure_policy: policy.clone(),
                },
                environment: BTreeMap::new(),
                execution: serde_json::Value::Null,
                deadline: Instant::now() + Duration::from_secs(2),
            };
            let result = hook.run(b"{}", hook.deadline);
            match policy {
                CompletionFailurePolicy::Continue => assert!(result.is_ok()),
                CompletionFailurePolicy::Fail => assert_eq!(
                    result.unwrap_err().to_string(),
                    "worker completion exited with status 7"
                ),
            }
        }
    }
}
