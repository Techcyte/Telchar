#!/usr/bin/env python3
"""Run isolated Nix benchmark VMs and compare retained measurements."""

import argparse
import json
import os
import platform
import shutil
import statistics
import subprocess
import uuid
from pathlib import Path


def cell(record):
    return (
        record["mode"],
        record["scenario"],
        record["width"],
        record["graph_nodes"],
        record["client_slots"] if record["mode"].endswith("builders") else None,
        record["graph_concurrency"] if record["mode"] == "telchar-store" else None,
    )


def summarize(runs):
    values = {}
    expected = None
    for run in runs:
        keys = [cell(record) for record in run]
        if not keys or len(keys) != len(set(keys)):
            raise ValueError("empty run or duplicate benchmark cells")
        if expected is not None and set(keys) != expected:
            raise ValueError("benchmark cells differ between samples")
        expected = set(keys)
        for record in run:
            if not record["clients"] or any(
                c["status"] != 0 for c in record["clients"]
            ):
                raise ValueError("benchmark contains failed clients")
            key = cell(record)
            row = values.setdefault(key, {"times": [], "ssh": [], "cache": []})
            row["times"].append(max(c["wall_seconds"] for c in record["clients"]))
            row["ssh"].append(
                sum(v["frame_bytes"] for k, v in record["wire"].items() if k != "cache")
            )
            row["cache"].append(record["wire"]["cache"]["frame_bytes"])
    if not values:
        raise ValueError("no benchmark samples")
    return {
        key: {
            "samples": len(row["times"]),
            "seconds": {
                "median": statistics.median(row["times"]),
                "min": min(row["times"]),
                "max": max(row["times"]),
            },
            "ssh_bytes": statistics.median(row["ssh"]),
            "cache_bytes": statistics.median(row["cache"]),
        }
        for key, row in values.items()
    }


def compare(before, after):
    if before.keys() != after.keys():
        raise ValueError("cannot compare different cells/workloads")
    lines = [
        "| Cell | Before seconds | After seconds | Change |",
        "| --- | ---: | ---: | ---: |",
    ]
    for key in sorted(before, key=str):
        a, b = before[key]["seconds"]["median"], after[key]["seconds"]["median"]
        if a <= 0:
            raise ValueError("baseline duration must be positive")
        lines.append(f"| {key} | {a:.3f} | {b:.3f} | {(b / a - 1) * 100:+.1f}% |")
    return "\n".join(lines)


def decode(raw):
    try:
        return json.loads(raw)
    except json.JSONDecodeError as error:
        raise ValueError("invalid benchmark JSON") from error


def load(directory):
    manifest = decode((directory / "run.json").read_text())
    return summarize(
        [decode((directory / name).read_text()) for name in manifest["results"]]
    )


def run(args):
    repository = Path(__file__).resolve().parent.parent
    destination = args.output.resolve()
    if destination.is_relative_to(repository):
        raise ValueError("retain benchmark evidence outside the source repository")
    destination.mkdir(parents=True, exist_ok=False)
    revision = subprocess.check_output(
        ["jj", "log", "-r", "@", "--no-graph", "-T", "commit_id"],
        cwd=repository,
        text=True,
    ).strip()
    manifest = {
        "label": args.label,
        "revision": revision,
        "suite": args.suite,
        "host": platform.uname()._asdict(),
        "results": [],
        "outputs": [],
    }
    (destination / "flake.lock").write_bytes((repository / "flake.lock").read_bytes())
    (destination / "source.patch").write_bytes(
        subprocess.check_output(["jj", "diff", "--git"], cwd=repository)
    )
    (destination / "run.json").write_text(json.dumps(manifest, indent=2) + "\n")
    check = "nixos-daemon-benchmark" + ("-matrix" if args.suite == "matrix" else "")
    for index in range(args.samples):
        # A distinct derivation forces execution rather than reusing cached timing data.
        expression = (
            "let f = builtins.getFlake "
            + json.dumps("git+file://" + str(repository))
            + "; in "
            + "f.checks.x86_64-linux."
            + check
            + ".overrideTestDerivation (_: { benchmarkRun = "
            + json.dumps(str(uuid.uuid4()))
            + "; })"
        )
        command = [
            "nix",
            "build",
            "--impure",
            "--expr",
            expression,
            "--no-link",
            "--builders",
            "",
            "--max-jobs",
            "2",
            "-L",
            "--json",
        ]
        print(f"Running {args.label}: sample {index + 1}/{args.samples}", flush=True)
        result = subprocess.run(
            command, cwd=repository, stdout=subprocess.PIPE, text=True, check=True
        )
        output = Path(decode(result.stdout)[0]["outputs"]["out"])
        sample = destination / f"sample-{index + 1}"
        shutil.copytree(output, sample)
        manifest["results"].append(
            str(sample.relative_to(destination) / "daemon-benchmark.json")
        )
        manifest["outputs"].append(str(output))
        derivation = subprocess.check_output(
            ["nix-store", "-q", "--deriver", str(output)],
            text=True,
            env={**os.environ, "PAGER": "cat"},
        ).strip()
        with (sample / "driver.log").open("w") as log:
            subprocess.run(
                ["nix", "log", derivation],
                stdout=log,
                stderr=subprocess.STDOUT,
                check=True,
            )
        (destination / "run.json").write_text(json.dumps(manifest, indent=2) + "\n")
    summary = summarize(
        [decode((destination / name).read_text()) for name in manifest["results"]]
    )
    report = [
        f"# Benchmark: {args.label}",
        "",
        "Per-cell largest client duration (not pair makespan); medians across independent VM runs.",
        "",
    ]
    for key, row in summary.items():
        report.append(f"- {key}: {json.dumps(row, sort_keys=True)}")
    (destination / "summary.md").write_text("\n".join(report) + "\n")
    print("\n".join(report))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    execute = commands.add_parser("run")
    execute.add_argument("--label", required=True)
    execute.add_argument("--output", type=Path, required=True)
    execute.add_argument("--suite", choices=["matrix", "contract"], default="matrix")
    execute.add_argument("--samples", type=int, default=3)
    diff = commands.add_parser("compare")
    diff.add_argument("before", type=Path)
    diff.add_argument("after", type=Path)
    args = parser.parse_args()
    if args.command == "run":
        if not 1 <= args.samples <= 20:
            parser.error("--samples must be between 1 and 20")
        run(args)
    else:
        print(compare(load(args.before), load(args.after)))


if __name__ == "__main__":
    main()
