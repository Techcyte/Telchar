"""Gate one output transfer in the disposable SSH qualification package."""

import pathlib
import sys

path = pathlib.Path(sys.argv[1]) / "crates/telchar/src/backend/static_ssh.rs"
source = path.read_text()
before = "    collecting(worker_closure)?;\n"
after = before + '''    if build.derivation_path().ends_with(b"-speculative-parent.drv") {
        std::fs::write("/var/lib/telchar-gates/parent-collecting", b"collecting")?;
        let _gate = std::fs::read("/var/lib/telchar-gates/parent-release")?;
        if std::path::Path::new("/var/lib/telchar-gates/fail-parent").exists() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "qualification parent output rejected"));
        }
    }
'''
assert source.count(before) == 1
source = source.replace(before, after)
before = "    let mut remote = WorkerClient::connect(stream)?;\n    let mut remote_outputs = Vec::with_capacity(outputs.len());"
after = '''    if outputs.iter().any(|path| path.ends_with("-restart-wait-speculative-parent")) {
        std::fs::write("/var/lib/telchar-gates/recovery-waiting", b"waiting")?;
        let _gate = std::fs::read("/var/lib/telchar-gates/recovery-release")?;
    }
''' + before
assert source.count(before) == 1
path.write_text(source.replace(before, after))

path = pathlib.Path(sys.argv[1]) / "crates/telchar/src/service/session/node.rs"
source = path.read_text()
before = "    if durable_execution_owned.get()\n        && !build_already_succeeded\n        && let Err(error) = crate::persistence::complete_shared_build_success("
after = '''    if derivation_path.ends_with("-speculative-child.drv")
        && std::path::Path::new("/var/lib/telchar-gates/expire-promotion").exists()
    {
        std::fs::write("/var/lib/telchar-gates/promotion-ready", b"ready")?;
        let _gate = std::fs::read("/var/lib/telchar-gates/promotion-release")?;
    }
''' + before
assert source.count(before) == 1
path.write_text(source.replace(before, after))
