"""Record bounded client requests from disposable qualification VM sessions."""

import os
import subprocess
import sys
import tempfile
import threading
from pathlib import Path

LIMIT = 16 * 1024 * 1024
os.umask(0o077)
directory = Path(sys.argv[1])
directory.mkdir(exist_ok=True)
fd, path = tempfile.mkstemp(prefix="session-", suffix=".wire", dir=directory)
process = subprocess.Popen(sys.argv[2:], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
errors = []
assert process.stdin is not None
assert process.stdout is not None
request_pipe = process.stdin
response_pipe = process.stdout


def forward_requests():
    total = 0
    try:
        with os.fdopen(fd, "wb") as capture:
            while data := os.read(sys.stdin.fileno(), 65536):
                total += len(data)
                if total > LIMIT:
                    raise ValueError("qualification request capture exceeds limit")
                capture.write(data)
                capture.flush()
                request_pipe.write(data)
                request_pipe.flush()
        request_pipe.close()
    except (OSError, ValueError) as error:
        errors.append(str(error))
        process.terminate()


thread = threading.Thread(target=forward_requests, daemon=True)
thread.start()
while data := os.read(response_pipe.fileno(), 65536):
    sys.stdout.buffer.write(data)
    sys.stdout.buffer.flush()
status = process.wait()
if errors:
    print("qualification capture failed: " + "; ".join(errors), file=sys.stderr)
    sys.exit(1)
sys.exit(status)
