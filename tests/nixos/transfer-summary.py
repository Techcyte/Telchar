"""Summarize retained transfer rows and phase events from a benchmark console log."""

import collections
import json
import pathlib
import re
import statistics
import sys

rows = []
events = []
for line in pathlib.Path(sys.argv[1]).read_text().splitlines():
    if "TRANSFER_BENCHMARK {" in line:
        rows.append(json.loads(line.split("TRANSFER_BENCHMARK ", 1)[1]))
    if "TRANSFER_EVENTS {" in line:
        event = json.loads(line.split("TRANSFER_EVENTS ", 1)[1])
        event["events"] = [
            bytes(m).decode() if isinstance(m, list) else m for m in event["events"]
        ]
        events.append(event)


def spread(values):
    return {"median": statistics.median(values), "min": min(values), "max": max(values)}


for backend, variant in sorted(
    {(row["backend"], row.get("variant", "historical")) for row in rows}
):
    selected = [
        row
        for row in rows
        if row["backend"] == backend and row.get("variant", "historical") == variant
    ]
    assert len(selected) in [45, 50], (backend, variant, len(selected))
    assert all(row["packets_dropped"] == 0 for row in selected)
    print(backend, variant)
    for workload in sorted({r["workload"] for r in selected}):
        group = [row for row in selected if row["workload"] == workload]
        print(
            workload,
            json.dumps(
                {
                    key: spread([r[key] for r in group])
                    for key in [
                        "wall_seconds",
                        "link_bytes_bidirectional",
                        "measured_exchanges",
                        "tcp_payload_bytes_bidirectional",
                        "gateway_machine_cpu_seconds",
                        "worker_machine_cpu_seconds",
                    ]
                    if key in group[0]
                }
            ),
        )
        if workload == "chain":
            totals = [
                sum(row["wall_seconds"] for row in group if row["sample"] == s)
                for s in range(5)
            ]
            print("chain-total", json.dumps(spread(totals)))
    phases = collections.defaultdict(list)
    for run in events:
        if (
            run["backend"] != backend
            or run.get("variant", "historical") != variant
            or run["workload"] != "chain"
            or run["index"] != 0
        ):
            continue
        starts = {}
        for message in run["events"]:
            match = re.search(
                r'event="server.phase.(started|completed)" phase="([^"]+)"', message
            )
            if match:
                timestamp = int(message.split()[0]) / 1e9
                if match[1] == "started":
                    starts[match[2]] = timestamp
                else:
                    phases[match[2]].append(timestamp - starts[match[2]])
        base = next(
            int(m.split()[0]) / 1e9
            for m in run["events"]
            if 'phase="decode-build"' in m
        )
        print("timeline", run["sample"])
        for message in run["events"]:
            if any(
                key in message
                for key in [
                    "server.phase.",
                    "worker.build.requested",
                    "database.store_lease.created",
                    "shared_build.backend.assigned",
                    "nomad.build.placed",
                    "nomad.build.connected",
                    "backend.static_ssh.protocol.",
                    "inputs.selected",
                    "inputs.staged",
                    "nomad.callback.input_transfer.",
                    "nomad.callback.build.started",
                    "nomad.callback.outputs.collecting",
                    "nomad.callback.output_collection.completed",
                    "gateway.output.validated",
                    "benchmark-shell",
                    "nomad.api.request.completed",
                ]
            ):
                print(f"{int(message.split()[0]) / 1e9 - base:.6f}", message)
    print(
        "phase-durations",
        json.dumps(
            {phase: spread(values) for phase, values in phases.items()}, sort_keys=True
        ),
    )
