"""Compare recorded fixture requests without normalizing payload bytes."""

import collections
import json
import sys
from pathlib import Path


def load(path):
    sessions = json.loads(Path(path).read_text())
    builds = {}
    for session in sessions:
        for request in session["operations"]:
            if request["operation"] == "BuildDerivation":
                builds[request["fields"]["path"]] = request
    return sessions, builds


def main():
    left, left_builds = load(sys.argv[1])
    right, right_builds = load(sys.argv[2])
    if left_builds.keys() != right_builds.keys():
        raise ValueError("clients did not submit the same derivations")
    for label, sessions in [("reference", left), ("candidate", right)]:
        print(label, "sessions:", len(sessions))
        print(label, "handshakes:", sorted({
            (session["version"], tuple(session["features"])) for session in sessions
        }))
        sequences = collections.Counter(
            tuple(request["operation"] for request in session["operations"])
            for session in sessions
        )
        for sequence, count in sorted(sequences.items()):
            print(label, "sequence:", count, " -> ".join(sequence))
        options = {
            json.dumps(request["fields"], sort_keys=True)
            for session in sessions
            for request in session["operations"]
            if request["operation"] == "SetOptions"
        }
        print(label, "SetOptions:", sorted(options))
    for path, request in sorted(left_builds.items()):
        candidate = right_builds[path]
        print(path, "BuildDerivation bytes identical:", request["wire"] == candidate["wire"])
        for field in sorted(request["fields"].keys() | candidate["fields"].keys()):
            if request["fields"].get(field) != candidate["fields"].get(field):
                print("field difference:", field, request["fields"].get(field), candidate["fields"].get(field))
    for name in sorted({
        request["operation"] for sessions in [left, right]
        for session in sessions for request in session["operations"]
    }):
        payloads = [collections.Counter(
            request["wire"] for session in sessions for request in session["operations"]
            if request["operation"] == name
        ) for sessions in [left, right]]
        print(name, "payload multiset identical:", payloads[0] == payloads[1],
              "reference-only:", sum((payloads[0] - payloads[1]).values()),
              "candidate-only:", sum((payloads[1] - payloads[0]).values()))


if __name__ == "__main__":
    main()
