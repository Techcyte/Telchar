#!/usr/bin/env python3
"""Bounded worker-protocol double; subprocess I/O is the production SSH boundary."""
import struct
import sys
from pathlib import Path

root = Path("FIXTURE_ROOT")
mode = "FIXTURE_MODE"
source, sink = sys.stdin.buffer, sys.stdout.buffer


def integer():
    value = source.read(8)
    if not value:
        sys.exit(0)
    assert len(value) == 8
    return struct.unpack("<Q", value)[0]


def number(value):
    sink.write(struct.pack("<Q", value))


def string(value):
    number(len(value))
    sink.write(value + bytes((-len(value)) % 8))


def strings(values):
    number(len(values))
    for value in values:
        string(value)


def read_strings():
    result = []
    for _ in range(integer()):
        size = integer()
        result.append(source.read(size))
        source.read((-size) % 8)
    return result


def record(value):
    with (root / "calls").open("a") as file:
        file.write(value + "\n")


record("connect")
assert integer() == 0x6e697863
version = integer()
number(0x6478696f)
number(version)
sink.flush()
assert integer() == 0
number(0)
sink.flush()
assert integer() == 0
assert integer() == 0
string(b"2.34.8")
number(1)
number(0x616c7473)
sink.flush()
while True:
    operation = integer()
    paths = read_strings()
    if operation == 40:  # QueryMissing
        assert len(paths) == 3
        number(0x616c7473)
        strings([])
        strings([])
        strings(paths[1:])
        number(0)
        number(0)
    elif operation == 31:  # QueryValidPaths
        substitute = integer()
        if substitute:
            assert len(paths) == 2
            record("substitute")
            if mode != "miss":
                (root / "installed").touch()
            if mode == "error":
                sys.exit(1)
            if mode == "timeout":
                # No timing gate: block until the production watchdog kills us.
                source.read(1)
                sys.exit(2)
        number(0x616c7473)
        strings(paths[:1] if paths and (root / "installed").exists() else [])
    else:
        raise AssertionError(operation)
    sink.flush()
