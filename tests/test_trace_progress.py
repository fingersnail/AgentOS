import json
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory
from types import SimpleNamespace
import unittest
from unittest.mock import patch

from bench_q1 import trace_trial


class GuestTraceProgressTest(unittest.TestCase):
    def replay(self, status, completed, failed, route="registered", error=None):
        turns = [dict(turn_id=str(n), phases=[]) for n in range(3)]
        plan = dict(copies=[dict(instance="one", template="g")], groups={"g": {"turns": turns}},
                    route_plan_sha256="registered")
        args = SimpleNamespace(kernel=None, trace_limit=1, timeout=2)
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            summary = dict(route_plan_sha256=route, completed_turns=completed, failed_turns=failed,
                           host_start_ns=100, host_end_ns=300, elapsed_ns=200)
            (root / "guest-summary.json").write_text(json.dumps(summary))
            (root / "wakes.jsonl").write_text('{"kind":"wake"}\n' * 3)
            window = dict(expected_cpus=1, start=dict(threads={"1":[1,0]}, at_ns=100),
                          end=dict(threads={"1":[151,10]}, at_ns=300))
            (root / "vcpu-window.json").write_text(json.dumps(window))
            with patch("bench_q1.guest_trace", side_effect=error, return_value=dict(status=status, reason="guest receipt")):
                return trace_trial(args, None, plan, "guest", "full", root, None)

    def test_failed_guest_counts_terminal_turns_without_publishing_a_rate(self):
        row = self.replay("FAIL", 2, 1)
        self.assertEqual((row["status"], row["completed"], row["failed_turns"], row["expected_turns"]),
                         ("FAIL", 2, 1, 3))
        self.assertEqual(row["wake_samples"], 3)
        self.assertIsNone(row["throughput_per_s"])
        self.assertIsNone(row["adjusted_throughput_per_s"])

    def test_timeout_retains_a_matching_guest_summary(self):
        for error in (None, subprocess.TimeoutExpired("guest", 2)):
            with self.subTest(error=error):
                row = self.replay("TIMEOUT", 1, 1, error=error)
                self.assertEqual((row["status"], row["completed"], row["failed_turns"], row["expected_turns"]),
                                 ("TIMEOUT", 1, 1, 3))

    def test_unrelated_or_invalid_counts_are_unknown(self):
        for completed, failed, route in ((2, 1, "other"), (4, 0, "registered"), (2, 2, "registered")):
            with self.subTest(completed=completed, failed=failed, route=route):
                row = self.replay("FAIL", completed, failed, route)
                self.assertIsNone(row["completed"])
                self.assertIsNone(row["throughput_per_s"])

    def test_full_guest_keeps_its_measured_throughput(self):
        row = self.replay("PASS", 3, 0)
        self.assertEqual((row["status"], row["completed"], row["throughput_per_s"]), ("MEASURED", 3, 15_000_000))
        self.assertGreater(row["adjusted_throughput_per_s"], row["throughput_per_s"])
