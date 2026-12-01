#!/usr/bin/env python3
"""Bounded test peer: records BuildDerivation receipt, returns failure or drops."""
import os
import struct
import sys

source = sys.stdin.buffer
sink = sys.stdout.buffer
last = 0x616C7473


def integer():
    value = source.read(8)
    if not value:
        raise EOFError
    return struct.unpack("<Q", value)[0]


def string():
    size = integer()
    if size > 1024 * 1024:
        raise ValueError("oversized test request")
    value = source.read(size)
    source.read((-size) % 8)
    return value


def strings():
    count = integer()
    if count > 1024:
        raise ValueError("oversized test collection")
    return [string() for _ in range(count)]


def write(*values):
    for value in values:
        if isinstance(value, int):
            sink.write(struct.pack("<Q", value))
        else:
            sink.write(struct.pack("<Q", len(value)))
            sink.write(value)
            sink.write(bytes((-len(value)) % 8))
    sink.flush()


try:
    with open(os.environ["SSH_TEST_RECEIPTS"], "a") as receipts:
        receipts.write("connect\n")
except (KeyError, OSError) as error:
    raise SystemExit(f"cannot record test connection: {error}") from error
if live_workers := os.environ.get("SSH_TEST_LIVE_WORKERS"):
    with open(live_workers, "a") as workers:
        workers.write(f"{os.getpid()}\n")
assert integer() == 0x6E697863
integer()
write(0x6478696F, (1 << 8) | 35)
integer()
integer()
write(b"test-peer", 1, last)
try:
    while True:
        operation = integer()
        if operation == 31:
            assert strings() == []
            assert integer() == 0
            write(last, 0)
        elif operation == 40:
            assert strings() == []
            write(last, 0, 0, 0, 0, 0)
        elif operation == 19:
            for _ in range(12):
                integer()
            for _ in range(integer()):
                string()
                string()
            write(last)
        elif operation == 36:
            string()
            for _ in range(integer()):
                for _ in range(4):
                    string()
            strings()
            string()
            string()
            strings()
            for _ in range(integer()):
                string()
                string()
            assert integer() == 0
            with open(os.environ["SSH_TEST_RECEIPTS"], "a") as receipts:
                receipts.write("build\n")
            if live_workers:
                live = 0
                with open(live_workers) as workers:
                    for pid in workers:
                        try:
                            os.kill(int(pid), 0)
                            live += 1
                        except ProcessLookupError:
                            pass
                with open(live_workers + ".counts", "a") as counts:
                    counts.write(f"{live}\n")
            if os.path.exists(os.environ["SSH_TEST_DROP"]):
                break
            write(last, 3, b"fixture build failed", 0, 0, 0, 0, 0)
        else:
            raise ValueError(f"unexpected operation {operation}")
except EOFError:
    pass
