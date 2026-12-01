//! Synchronous operator command gating newly completed, authoritative gateway outputs.

use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::time::Duration;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OutputHook(crate::service::post_build_hook::PostBuildHook);

impl OutputHook {
    pub fn new(
        executable: impl AsRef<Path>,
        arguments: impl IntoIterator<Item = impl AsRef<OsStr>>,
        timeout: Duration,
        maximum_input_bytes: usize,
    ) -> io::Result<Self> {
        crate::service::post_build_hook::PostBuildHook::new(
            executable,
            arguments,
            timeout,
            maximum_input_bytes,
        )
        .map(Self)
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "output hook configuration is invalid",
            )
        })
    }

    pub fn run(&self, outputs: &[String]) -> io::Result<()> {
        let started = std::time::Instant::now();
        tracing::debug!(event = "output_hook.started", output_count = outputs.len());
        let result = self.run_inner(outputs);
        tracing::debug!(event = "output_hook.completed", output_count = outputs.len(), success = result.is_ok(), error_kind = ?result.as_ref().err().map(io::Error::kind), elapsed_ms = started.elapsed().as_millis());
        result
    }

    fn run_inner(&self, outputs: &[String]) -> io::Result<()> {
        self.0
            .run_named(outputs, "output_hook")
            .map_err(|_| io::Error::other("output hook command failed"))
    }
}
