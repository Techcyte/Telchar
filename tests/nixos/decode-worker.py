"""Decode fixture-only client captures, rejecting unknown request boundaries."""

import json
import struct
import sys
from pathlib import Path


class Requests:
    def __init__(self, data):
        self.data = data
        self.offset = 0

    def take(self, count):
        end = self.offset + count
        if count < 0 or end > len(self.data):
            raise ValueError("truncated worker request")
        result = self.data[self.offset:end]
        self.offset = end
        return result

    def word(self):
        return struct.unpack("<Q", self.take(8))[0]

    def string(self):
        size = self.word()
        result = self.take(size).decode()
        if any(self.take((-size) % 8)):
            raise ValueError("nonzero padding")
        return result

    def strings(self):
        return [self.string() for _ in range(self.word())]

    def decode(self):
        if self.word() != 0x6E697863:
            raise ValueError("client magic mismatch")
        version = self.word()
        features = self.strings() if version >= 0x126 else []
        if self.word():
            self.word()
        self.word()
        operations = []
        while self.offset < len(self.data):
            start = self.offset
            code = self.word()
            fields = {}
            if code == 19:
                name = "SetOptions"
                fields["values"] = [self.word() for _ in range(12)]
                fields["overrides"] = {
                    self.string(): self.string() for _ in range(self.word())
                }
            elif code in (1, 10, 11, 26, 38):
                name = {1: "IsValidPath", 10: "EnsurePath", 11: "AddTempRoot", 26: "QueryPathInfo", 38: "NarFromPath"}[code]
                fields["path"] = self.string()
            elif code in (31, 40, 9, 46):
                name = {31: "QueryValidPaths", 40: "QueryMissing", 9: "BuildPaths", 46: "BuildPathsWithResults"}[code]
                fields["paths"] = self.strings()
                if code != 40:
                    fields["flag"] = self.word()
            elif code == 36:
                name = "BuildDerivation"
                fields["path"] = self.string()
                fields["outputs"] = [
                    [self.string() for _ in range(4)] for _ in range(self.word())
                ]
                fields["inputs"] = self.strings()
                fields["system"] = self.string()
                fields["builder"] = self.string()
                fields["arguments"] = self.strings()
                fields["environment"] = {
                    self.string(): self.string() for _ in range(self.word())
                }
                fields["mode"] = self.word()
            elif code == 44:
                name = "AddMultipleToStore"
                fields["repair"] = self.word()
                fields["dontCheckSigs"] = self.word()
                sizes = []
                while size := self.word():
                    sizes.append(size)
                    self.take(size)
                fields["frameSizes"] = sizes
            else:
                raise ValueError(f"unknown worker operation {code} at {start}")
            operations.append({
                "operation": name,
                "fields": fields,
                "wire": self.data[start:self.offset].hex(),
            })
        return {"version": version, "features": features, "operations": operations}


def main():
    reports = []
    paths = sorted(Path(sys.argv[1]).glob("*.wire"))
    if not paths:
        raise ValueError("no client sessions captured")
    for path in paths:
        if path.stat().st_size > 16 * 1024 * 1024:
            raise ValueError("capture exceeds limit")
        reports.append(Requests(path.read_bytes()).decode())
    print(json.dumps(reports, indent=2, sort_keys=True))


if __name__ == "__main__":
    main()
