"""Capture reports observed work independently of the task's offline checker."""

import json
import tempfile
import unittest
from pathlib import Path

from q1.bundle_gateway import write_capture


class RegisteredCapture(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.plan = {
            "sha256": "script",
            "rounds": [{}, {}],
            "round_sha256": ["start", "end"],
            "logical_bytes": [4, 4],
        }
        (self.root / "logical-plans.json").write_text(json.dumps({"demo": self.plan}))
        (self.root / "gateway-outputs.json").write_text(json.dumps([{"id": 0, "file": {"sha256": "delivery"}}]))
        self.row = {
            "id": 0,
            "task": "demo",
            "message": "m",
            "answer_sha256": "delivery",
            "file": {"sha256": "delivery"},
            "session_status": "complete",
        }
        self.wire = [
            {
                "message": "m",
                "start_ns": i,
                "status": "complete",
                "target_ns": [0],
                "logical_round": i,
                "logical_sha256": sha,
                "logical_tokens": 1,
                "script_sha256": "script",
            }
            for i, sha in enumerate(self.plan["round_sha256"])
        ]

    def capture(self, success):
        raw = "".join(json.dumps(item) + "\n" for item in self.wire)
        (self.root / "delay.jsonl").write_text(raw)
        result = {
            "rows": [self.row],
            "actual_http": 2,
            "expected_http": 2,
            "control_requests": 0,
            "script_sha256": "script",
        }
        rc = write_capture(self.root, result, 1)
        receipt = json.loads((self.root / "capture.json").read_bytes())
        self.assertEqual(rc, int(not success))
        self.assertEqual(receipt["status"], "collected" if success else "failed")
        self.assertEqual(receipt["rows"], [self.row])
        self.assertEqual((self.root / "delay.jsonl").read_text(), raw)
        self.assertEqual(receipt["collection_status"], "recorded")
        self.assertEqual(receipt["replay_status"], "matched" if success else "incomplete")
        return receipt

    def test_same_count_script_error_even_with_final_clock_event(self):
        self.row["script_error"] = "file task ended without the scripted completion"
        self.assertIn("script_error", self.capture(False)["reason"])

    def test_same_count_terminal_error_and_unfinished_lane(self):
        self.wire[1] = {
            "message": "m",
            "start_ns": 1,
            "status": "error",
            "reason": "shell job ended in state timed_out",
        }
        self.assertIn("timed_out", self.capture(False)["reason"])

    def test_session_timeout_with_matching_reply_count(self):
        self.row["session_status"] = "timeout"
        self.assertIn("timeout", self.capture(False)["reason"])

    def test_duplicate_turn_cannot_replace_registered_last_turn(self):
        self.wire[1] = dict(self.wire[0], start_ns=1)
        self.assertIn("round 1", self.capture(False)["reason"])

    def test_missing_file_does_not_count_as_delivery(self):
        self.row.pop("file")
        self.row["answer_sha256"] = None
        self.capture(False)

    def test_rejected_answer_and_unavailable_timing_do_not_change_completed_replay(self):
        self.row.update(passed=False, reason="original answer rejected", observer_reconnects=1)
        for call in self.wire:
            call.pop("target_ns")
        self.capture(True)
