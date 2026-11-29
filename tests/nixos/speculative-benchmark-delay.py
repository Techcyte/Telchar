"""Model bounded validation latency in a disposable SSH benchmark package."""
import pathlib
import sys

path = pathlib.Path(sys.argv[1]) / "crates/telchar/src/backend/static_ssh.rs"
source = path.read_text()
before = "    collecting(worker_closure)?;\n"
assert source.count(before) == 1
path.write_text(source.replace(before, before + "    std::thread::sleep(Duration::from_secs(1));\n"))
