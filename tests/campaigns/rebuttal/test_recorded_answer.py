"""Reference availability and replayed checker outcomes are separate evidence."""

import base64
import hashlib
import unittest

from campaigns.rebuttal.e6_recorded_answer import lanes
from campaigns.rebuttal.recorded_answer import rejected_checks, verify_workspace
from q1.workspace_archive import FORMAT


class RecordedAnswerTest(unittest.TestCase):
    def setUp(self):
        self.verdict = {"passed": False, "failed_checks": ["check_output"]}
        self.record = {
            "task": "example",
            "sha256": "envelope",
            "first": self.verdict,
            "recheck": self.verdict,
            "attribution": "reference_unavailable",
            "reference_equal": None,
        }

    def test_missing_reference_allows_two_real_rejections(self):
        for tag in ("reference_unavailable", "answer_mismatch", "checker_rejected"):
            record = dict(self.record, attribution=tag)
            self.assertEqual(rejected_checks(record, "example", "envelope"), [{"check_output"}] * 2)

    def test_missing_reference_does_not_establish_a_rejection(self):
        for change in (
            {"first": None},
            {"recheck": None},
            {"recheck": {"passed": True}},
            {"first": {"passed": False, "failed_checks": []}},
            {"reference_equal": True},
            {"attribution": "checker_timing"},
            {"sha256": "other"},
            {"task": "other"},
        ):
            with self.subTest(change=change), self.assertRaises(ValueError):
                rejected_checks({**self.record, **change}, "example", "envelope")

    def test_recorded_output_requires_same_bytes_names_and_modes(self):
        path = "/app/result"
        file = {"kind": "file", "path": path, "base64": base64.b64encode(b"a"), "length": 1, "mode": 0o644}
        original = {path: {"bytes": 1, "mode": 0o644, "sha256": hashlib.sha256(b"a").hexdigest()}}
        verify_workspace({"format": FORMAT, "entries": [file]}, original)
        for items in (
            [],
            [file, file],
            [dict(file, path="/app/new")],
            [dict(file, mode=0o600)],
            [dict(file, base64=base64.b64encode(b"b"))],
        ):
            with self.subTest(items=items), self.assertRaises(ValueError):
                verify_workspace({"format": FORMAT, "entries": items}, original)

    def test_equal_counts_do_not_replace_matching_lane_ids(self):
        self.assertEqual(lanes([{"id": 1}, {"id": 0}], 2), [{"id": 0}, {"id": 1}])
        with self.assertRaises(ValueError):
            lanes([{"id": 0}, {"id": 0}], 2)
