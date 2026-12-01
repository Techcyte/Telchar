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
        self.0
            .run_named(outputs, "output_hook")
            .map_err(|_| io::Error::other("output hook command failed"))
    }
}
