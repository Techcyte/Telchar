"""Measure bounded zstd NAR streams from a real local Nix closure."""

import hashlib
import json
import pathlib
import subprocess
import sys
import tempfile
import time

package = sys.argv[1]
paths = subprocess.check_output(["nix-store", "-qR", package], text=True).splitlines()
with tempfile.TemporaryDirectory(prefix="transfer-corpus-") as directory:
    root = pathlib.Path(directory)
    nars = []
    for index, path in enumerate(paths):
        nar = root / str(index)
        with nar.open("wb") as sink:
            subprocess.run(["nix-store", "--dump", path], stdout=sink, check=True)
        nars.append(nar)
    raw_bytes = sum(nar.stat().st_size for nar in nars)
    for sample in range(5):
        for mode in ["per-path", "batch"]:
            groups = [[nar] for nar in nars] if mode == "per-path" else [nars]
            compressed_bytes = 0
            started = time.monotonic()
            for index, group in enumerate(groups):
                compressed = root / ("compressed-" + str(index))
                digest = hashlib.sha256()
                with compressed.open("wb") as sink:
                    process = subprocess.Popen(
                        ["zstd", "-3", "-c", "--threads=1"],
                        stdin=subprocess.PIPE,
                        stdout=sink,
                    )
                    assert process.stdin
                    for nar in group:
                        with nar.open("rb") as source:
                            while chunk := source.read(65536):
                                digest.update(chunk)
                                process.stdin.write(chunk)
                    process.stdin.close()
                    assert process.wait() == 0
                compressed_bytes += compressed.stat().st_size
                expanded = hashlib.sha256()
                process = subprocess.Popen(
                    ["zstd", "-d", "-c", str(compressed)], stdout=subprocess.PIPE
                )
                assert process.stdout
                while chunk := process.stdout.read(65536):
                    expanded.update(chunk)
                assert process.wait() == 0
                assert expanded.digest() == digest.digest()
                compressed.unlink()
            print(
                "TRANSFER_COMPRESSION "
                + json.dumps(
                    {
                        "sample": sample,
                        "mode": mode,
                        "package": package,
                        "paths": len(paths),
                        "nar_bytes": raw_bytes,
                        "compressed_bytes": compressed_bytes,
                        "encode_and_verify_seconds": time.monotonic() - started,
                    }
                ),
                flush=True,
            )
