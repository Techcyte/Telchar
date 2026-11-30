"""Apply observation-only probes to disposable benchmark package sources."""

import pathlib
import sys

root = pathlib.Path(sys.argv[1])


def replace(path, before, after):
    file = root / path
    source = file.read_text()
    assert source.count(before) == 1, (path, before, source.count(before))
    file.write_text(source.replace(before, after))


# Preserve existing events and phase semantics, but give every event subsecond time.
replace(
    "crates/telchar-telemetry/src/lib.rs",
    ".as_secs();\n        let trace_id",
    ".as_nanos();\n        let trace_id",
)

# Count completed, actual client operations, including health-probe connections.
# Stream type separates the remote SSH pipe from gateway-local daemon traffic.
client = root / "crates/nix-worker-protocol/src/client.rs"
source = client.read_text()
for name in [
    "connect_with_store_directory",
    "is_valid_path",
    "query_valid_paths",
    "query_path_info",
    "query_missing",
    "set_options",
    "build_derivation",
    "nar_from_path",
    "add_to_store_nar",
    "add_multiple_to_store",
    "build_paths_with_results",
    "ensure_path",
    "add_temporary_root",
    "add_indirect_root",
]:
    start = source.index("    pub fn " + name + "(")
    opening = source.index("{", start)
    depth = 1
    end = opening + 1
    while depth:
        depth += (source[end] == "{") - (source[end] == "}")
        end += 1
    body = source[opening + 1 : end - 1]
    probe = (
        '\n        tracing::info!(event = "benchmark.operation", operation = "'
        + name
        + '", stage = "started", stream = std::any::type_name::<S>());\n'
        + "        let result: io::Result<_> = (|| {"
        + body
        + "        })();\n"
        + '        tracing::info!(event = "benchmark.operation", operation = "'
        + name
        + '", stage = "completed", succeeded = result.is_ok(), stream = std::any::type_name::<S>());\n'
        + "        result\n    "
    )
    source = source[: opening + 1] + probe + source[end - 1 :]
client.write_text(source)

# Count actual gateway NAR exports by exact path, independently of source counters.
replace(
    "crates/telchar/src/store/daemon.rs",
    'event = "store.daemon.nar_from_path.completed",\n            nar_size,',
    'event = "store.daemon.nar_from_path.completed",\n            path = %String::from_utf8_lossy(path),\n            nar_size,',
)

# Observe actual WebSocket I/O, not repeated in-memory frame validation.
replace(
    "crates/telchar/src/nomad/callback_http.rs",
    "                    return Ok(bytes.to_vec());",
    """                    if bytes.len() >= 16 && &bytes[..4] == b"TLNW" {
                        tracing::info!(event = "benchmark.tlnw", stage = "received", kind = u16::from_be_bytes([bytes[6], bytes[7]]));
                    }
                    return Ok(bytes.to_vec());""",
)
replace(
    "crates/telchar/src/nomad/callback_http.rs",
    "        self.inner\n            .send(Message::Binary(message.into()))",
    """        if message.len() >= 16 && &message[..4] == b"TLNW" {
            tracing::info!(event = "benchmark.tlnw", stage = "encoded", kind = u16::from_be_bytes([message[6], message[7]]));
        }
        self.inner
            .send(Message::Binary(message.into()))""",
)
