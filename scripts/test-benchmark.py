#!/usr/bin/env python3
"""Behavioral contracts for retained benchmark comparisons."""

import argparse
import importlib.util
import json
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

spec = importlib.util.spec_from_file_location(
    "benchmark_tool", Path(__file__).with_name("benchmark.py")
)
assert spec is not None and spec.loader is not None
benchmark = importlib.util.module_from_spec(spec)
spec.loader.exec_module(benchmark)


def record(seconds, slots=2):
    return {
        "mode": "telchar-builders",
        "scenario": "single",
        "width": 64,
        "graph_nodes": 130,
        "client_slots": slots,
        "graph_concurrency": 8,
        "clients": [{"status": 0, "wall_seconds": seconds}],
        "wire": {"client-0": {"frame_bytes": 100}, "cache": {"frame_bytes": 20}},
    }


class Comparison(unittest.TestCase):
    def test_aggregates_samples_and_separates_cache_bytes(self):
        summary = benchmark.summarize([[record(4)], [record(2)], [record(3)]])
        row = next(iter(summary.values()))
        self.assertEqual(row["seconds"], {"median": 3, "min": 2, "max": 4})
        self.assertEqual(row["ssh_bytes"], 100)
        self.assertEqual(row["cache_bytes"], 20)
        self.assertEqual(row["samples"], 3)

    def test_rejects_failed_clients_and_inconsistent_cells(self):
        failed = record(1)
        failed["clients"][0]["status"] = 1
        with self.assertRaises(ValueError):
            benchmark.summarize([[failed]])
        with self.assertRaises(ValueError):
            benchmark.summarize([[record(1)], [record(1, slots=8)]])

    def test_compares_matching_cells_and_rejects_different_workloads(self):
        before = benchmark.summarize([[record(4)]])
        after = benchmark.summarize([[record(3)]])
        self.assertIn("-25.0%", benchmark.compare(before, after))
        with self.assertRaises(ValueError):
            benchmark.compare(before, benchmark.summarize([[record(3, slots=8)]]))


class Runner(unittest.TestCase):
    def test_independent_samples_retain_evidence_and_disable_remote_builders(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            output = root / "vm-output"
            output.mkdir()
            (output / "daemon-benchmark.json").write_text(json.dumps([record(3)]))
            commands = []

            def execute(command, **kwargs):
                commands.append(command)
                if command[:2] == ["nix", "build"]:
                    return subprocess.CompletedProcess(
                        command, 0, json.dumps([{"outputs": {"out": str(output)}}])
                    )
                kwargs["stdout"].write("retained driver log\n")
                return subprocess.CompletedProcess(command, 0)

            def capture(command, **kwargs):
                if command[:2] == ["nix-store", "-q"]:
                    return "/nix/store/test.drv\n"
                if "diff" in command:
                    return b""
                return "source-revision\n"

            args = argparse.Namespace(
                output=root / "evidence", label="unit", suite="matrix", samples=2
            )
            with (
                patch.object(benchmark.subprocess, "run", side_effect=execute),
                patch.object(benchmark.subprocess, "check_output", side_effect=capture),
            ):
                benchmark.run(args)
            builds = [
                command for command in commands if command[:2] == ["nix", "build"]
            ]
            self.assertEqual(len(builds), 2)
            self.assertNotEqual(
                builds[0][builds[0].index("--expr") + 1],
                builds[1][builds[1].index("--expr") + 1],
            )
            for command in builds:
                self.assertEqual(command[command.index("--builders") + 1], "")
            self.assertEqual(
                benchmark.load(args.output),
                benchmark.summarize([[record(3)], [record(3)]]),
            )
            self.assertEqual(
                (args.output / "sample-2" / "driver.log").read_text(),
                "retained driver log\n",
            )


if __name__ == "__main__":
    unittest.main()
