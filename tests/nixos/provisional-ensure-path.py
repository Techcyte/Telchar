"""Check the publication fence through an authenticated worker connection."""

import struct
import subprocess
import sys

connection = subprocess.Popen(
    [
        "ssh",
        "-i",
        "/root/.ssh/telchar",
        "-o",
        "IdentitiesOnly=yes",
        "-o",
        "StrictHostKeyChecking=no",
        "-o",
        "UserKnownHostsFile=/dev/null",
        "-o",
        "LogLevel=ERROR",
        "telchar-ingress@gateway",
    ],
    stdin=subprocess.PIPE,
    stdout=subprocess.PIPE,
)

assert connection.stdin is not None
assert connection.stdout is not None
input_stream = connection.stdin
output_stream = connection.stdout


def integer(value):
    input_stream.write(struct.pack("<Q", value))


def read_integer():
    return struct.unpack("<Q", output_stream.read(8))[0]


def read_string():
    length = read_integer()
    value = output_stream.read(length)
    output_stream.read(-length % 8)
    return value


integer(0x6E697863)
integer(0x126)
integer(0)
connection.stdin.flush()
assert read_integer() == 0x6478696F
assert read_integer() == 0x126
assert read_integer() == 0
integer(0)
integer(0)
connection.stdin.flush()
assert read_string() == b"telchar"
assert read_integer() == 1
assert read_integer() == 0x616C7473
integer(10)
path = sys.argv[1].encode()
integer(len(path))
connection.stdin.write(path + b"\0" * (-len(path) % 8))
connection.stdin.flush()
assert read_integer() == 0x63787470
assert read_string() == b"Error"
assert read_integer() == 0
assert read_string() == b"Error"
assert read_string() == b"EnsurePath output awaits prerequisite validation"
assert read_integer() == 0
assert read_integer() == 0
connection.stdin.close()
assert connection.wait(timeout=10) == 0
