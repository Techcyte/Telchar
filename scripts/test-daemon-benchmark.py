#!/usr/bin/env python3
"""Packet-accounting contracts for the benchmark's header-only captures."""

import importlib.util
import unittest
from pathlib import Path

spec = importlib.util.spec_from_file_location(
    "benchmark", Path(__file__).with_name("daemon-benchmark.py")
)
assert spec is not None and spec.loader is not None
benchmark = importlib.util.module_from_spec(spec)
spec.loader.exec_module(benchmark)


class PacketAccounting(unittest.TestCase):
    def test_counts_each_observed_link_once_and_separates_payload(self):
        fields = "100,10.0.0.1,10.0.0.2,46\n54,10.0.0.2,10.0.0.1,0\n"
        self.assertEqual(
            benchmark.packet_totals(fields),
            {"packets": 2, "frame_bytes": 154, "tcp_payload_bytes": 46},
        )

    def test_rejects_incomplete_capture_fields(self):
        with self.assertRaises(ValueError):
            benchmark.packet_totals("100,10.0.0.1,10.0.0.2,\n")

    def test_rejects_negative_lengths(self):
        with self.assertRaises(ValueError):
            benchmark.packet_totals("54,10.0.0.1,10.0.0.2,-1\n")


if __name__ == "__main__":
    unittest.main()
