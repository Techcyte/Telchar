"""Hold parent NAR transfer in the disposable Nomad qualification package."""
import pathlib
import sys

path = pathlib.Path(sys.argv[1]) / "crates/telchar/src/nomad/callback_service.rs"
source = path.read_text()
before = "                let metadata: PathManifestEntry =\n                    decode_metadata(frame.metadata(), limits.maximum_frame_metadata_bytes())?;"
after = '''                if derivation_path.ends_with("-speculative-parent.drv") {
                    std::fs::write("/var/lib/telchar-gates/parent-collecting", b"ready")?;
                    let _gate = std::fs::read("/var/lib/telchar-gates/parent-release")?;
                }
''' + before
assert source.count(before) == 1
path.write_text(source.replace(before, after))

path = pathlib.Path(sys.argv[1]) / "crates/telchar/src/nomad/backend.rs"
source = path.read_text()
before = '    if let Some(node) = execution.required_node() {\n'
after = before + '''        let node = if execution.build().derivation_path().ends_with(b"-withdraw-speculative-child.drv")
            || execution.build().derivation_path().ends_with(b"-validated-speculative-child.drv") {
            "unavailable-qualification-node"
        } else {
            node
        };
'''
assert source.count(before) == 1
path.write_text(source.replace(before, after))
