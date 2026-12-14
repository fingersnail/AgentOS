"""Regression cases for reviewing failed cells without grading them again."""

import hashlib
import json
import tempfile
import unittest
import zipfile
from pathlib import Path
from unittest.mock import patch

from campaigns.rebuttal import failure_review as review


class ReceiptReview(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.arm = self.root / "off"
        self.arm.mkdir()
        self.archive = self.arm / "grade-partial-checks.zip"
        self.entry = "checker-capture-foo/data/answers/0001-task/check.json"
        self.raw = b'{"first":{"passed":false},"recheck":{"passed":true}}'
        self.receipt = {
            "adapter_commit": "grader",
            "kernel_commit": "kernel",
            "key": "task",
            "side": "off",
            "exit_code": 124,
            "evidence": {},
        }
        self.attempt = {"grade_sha": "grader", "kernel_sha": "kernel", "cell": "task", "exp": "E6"}

    def grade(self):
        (self.arm / "receipt.json").write_text(json.dumps(self.receipt))
        return review.grade_arm(self.arm, "run", self.attempt, 2)

    def make_archive(self, checksum=None):
        checksum = checksum or hashlib.sha256(self.raw).hexdigest()
        with zipfile.ZipFile(self.archive, "w") as archive:
            archive.writestr(self.entry, self.raw)
            archive.writestr("manifest.json", json.dumps({"checks": {self.entry: checksum}}))

    def test_timeout_before_launch_has_no_negative_verdict(self):
        self.receipt["collector_error"] = "cell grading deadline elapsed before checker launch"
        a = self.grade()
        self.assertIn("before checker launch", a["reason"])
        self.assertEqual((a["unknown"], a["first_fail"], a["exit_code"]), (2, 0, 124))

    def test_deduplicate_private_and_returned_check_keep_original_failure(self):
        self.make_archive()
        self.receipt["evidence"][self.archive.name] = review.digest(self.archive)
        self.assertEqual(self.grade()["private_only"], 1)
        copied = self.arm / "data/gateway/answers/0001-task/check.json"
        copied.parent.mkdir(parents=True)
        copied.write_bytes(self.raw)
        name = str(copied.relative_to(self.arm))
        self.receipt["evidence"][name] = review.digest(copied)
        result = self.grade()
        self.assertEqual(
            (result["first_fail"], result["recheck_pass"], result["unknown"], result["private_only"]),
            (1, 1, 1, 0),
        )
        copied.write_text('{"first":{"passed":true}}')
        self.receipt["evidence"][name] = review.digest(copied)
        with self.assertRaisesRegex(ValueError, "Conflicting"):
            self.grade()

    def test_unbound_zip_stays_separate_from_receipt(self):
        self.make_archive()
        stall = self.arm / "grade-stall.json"
        stall.write_text(
            json.dumps(
                {"cause": "maximum elapsed", "files": {"checker-workspace/" + self.entry: [len(self.raw), 0]}}
            )
        )
        result = self.grade()
        self.assertEqual(json.loads(result["legacy_observation"])["first_fail"], 1)
        self.assertEqual((result["first_fail"], result["unknown"], result["sampled_private"]), (0, 2, 1))
        self.assertFalse(result["archive_bound"])

    def test_cannot_use_a_tampered_archive_or_out_of_scope_path(self):
        self.make_archive("broken")
        with self.assertRaisesRegex(ValueError, "Partial check changed"):
            list(review.partial_checks(self.archive))
        self.entry = "checker-capture-x/data/answers/../check.json"
        self.make_archive()
        with self.assertRaisesRegex(ValueError, "Unexpected"):
            list(review.partial_checks(self.archive))

    def test_provider_join_preserves_duplicate_wire_calls(self):
        request = {
            "request_sha256": "in",
            "session": 1,
            "status": "complete",
            "origin_sha256": "out",
            "forwarded_sha256": "out",
        }
        call = {"wire_request_sha256": "in", "session": 1, "status": "complete", "sha256": "out"}
        events = [dict(request, start_ns=t) for t in (20, 10)]
        calls = [dict(call, start_ns=t) for t in (21, 11)]
        pairs = review.join_wire(events, calls)
        self.assertEqual([(a["start_ns"], b["start_ns"]) for a, b in pairs], [(10, 11), (20, 21)])
        for corrupt in (calls[:1], calls + calls, [calls[0], dict(calls[1], sha256="changed")]):
            with self.assertRaises(ValueError):
                review.join_wire(events, corrupt)

    def test_409_rejections_do_not_hide_later_success_or_transport_failure(self):
        error = {
            "request_sha256": "in",
            "session": 0,
            "status": "error",
            "start_ns": 1,
            "forwarded_frames": 0,
            "transport_error": False,
        }
        rejected = {
            "wire_request_sha256": "in",
            "session": 0,
            "status": "upstream_error",
            "start_ns": 2,
            "http_status": 409,
        }
        self.assertEqual(len(review.join_wire([error], [rejected])), 1)
        with self.assertRaises(ValueError):
            review.join_wire([dict(error, transport_error=True)], [rejected])
        control = {
            "round": 1,
            "activity": "job",
            "id": "wait",
            "output": "out",
            "version": 1,
            "state": "running",
            "total_bytes": 0,
            "next_offset": 0,
        }
        terminal = dict(
            control,
            state="timed_out",
            version=2,
            offset=0,
            exit_code=None,
            stream="stdout+stderr",
            truncated=False,
            text="",
        )
        wire = [
            ({"status": "complete", "shell_control": control}, {}),
            (
                dict(
                    error,
                    request_sha256="read",
                    stage="fixed gateway",
                    reason="shell job ended in state timed_out",
                ),
                {"ordinal": 2},
            ),
            (dict(error, reason="v2 expected a named worker assignment"), {}),
            ({"status": "complete"}, {}),
        ]
        self.assertIsNone(review.expired_chain(wire, {}))
        pages = {2: {"wait": {"call": "wait", "result": json.dumps(terminal)}}}
        chain = review.expired_chain(wire, pages)
        terminal["activity"] = "other"
        pages[2]["wait"]["result"] = json.dumps(terminal)
        with self.assertRaisesRegex(ValueError, "inconsistent timed-out shell"):
            review.expired_chain(wire, pages)
        self.assertEqual(
            (chain["later_requests"], chain["later_assignment_errors"], chain["later_completed"]), (2, 1, 1)
        )

    def test_failed_check_and_matched_replay_have_independent_figure_columns(self):
        job = {
            "exp": "E6",
            "check_status": "failed",
            "original_verdict": "unknown",
            "replay_status": "matched",
            "performance": "eligible",
        }
        counts = {k: {v: 1} for k, v in job.items() if k != "exp"}
        figure = {
            "experiment": "E6",
            "registered": "1",
            "Check failed": "1",
            "Check done": "0",
            "Rejected": "0",
            "Recorded fail": "0",
            "Passed": "0",
            "Matched": "1",
            "Eligible": "1",
        }
        review.crosscheck([job], [figure], {"execution": counts})
        for key, value in (("Eligible", "0"), ("Matched", "0"), ("Rejected", "1")):
            with self.assertRaisesRegex(ValueError, "Figure differs"):
                review.crosscheck([job], [dict(figure, **{key: value})], {"execution": counts})

    def test_follower_archives_once_per_failure_set_and_checks_final_snapshot(self):
        report = self.root / "report"
        ledger = report / "supplements/repairs"
        ledger.mkdir(parents=True)

        def publish(key, checksum):
            (report / "execution-snapshot.json").write_text(
                json.dumps({"snapshot_sha256": key * 64, "files": {"failures.csv": checksum}})
            )
            (ledger / "index.json").write_text(json.dumps({"snapshot": key * 64}))

        publish("a", "input")
        changes = iter([("b", "input"), ("c", "new"), ("d", "new")])

        def tick(_):
            key, checksum = next(changes)
            publish(key, checksum)
            if key == "d":
                (report / "complete.json").touch()

        with (
            patch.object(review.time, "sleep", side_effect=tick),
            patch.object(
                review, "review", side_effect=lambda root, dest, revision, key: {"snapshot": key}
            ) as run,
            patch("builtins.print"),
        ):
            review.follow(self.root, self.root / "archive", "revision")
        self.assertEqual([c.args[3] for c in run.call_args_list], [k * 64 for k in "acd"])

    def test_an_independent_grader_cannot_replace_or_relabel_the_capture(self):
        register = self.root / "retests"
        register.mkdir()
        evidence = {
            "grade_only": True,
            "source_run": "original",
            "grade_run": "original-grade-repaired",
            "grade_commit": "repaired",
            "kernel_commit": "kernel",
            "capture_seal_sha256": "different",
        }
        (register / "original-grade-repaired.json").write_text(json.dumps(evidence))
        with self.assertRaisesRegex(ValueError, "not bound"):
            list(review.regrade_arms(self.root, "original", "sealed", self.attempt, 2))

    def test_observer_revisions_count_once_and_cannot_leak_into_a_different_attempt(self):
        register = self.root / "retests"
        register.mkdir()
        log = self.root / "observations"
        stream = []
        for raw in (b'{"first":{"passed":false}}', self.raw):
            sha = hashlib.sha256(raw).hexdigest()
            (self.root / sha).write_bytes(raw)
            stream.append(json.dumps({"object": sha, "path": self.entry}))
        log.write_text("\n".join(stream))
        index = {
            "run_id": "run",
            "capture_seal_sha256": "seal",
            "grading_commit": "grader",
            "observations": str(log),
            "observations_sha256": review.digest(log),
            "objects": str(self.root),
            "observed": {"gateway": {"first": 1, "rechecked": 1, "first_passed": 0, "recheck_passed": 1}},
        }
        (register / "run-preserved-original-checks.json").write_text(json.dumps(index))
        result = review.observed_checks(self.root, "run", "seal", "grader")
        self.assertEqual((result["first_fail"], result["recheck_pass"]), (1, 1))
        with self.assertRaisesRegex(ValueError, "another attempt"):
            review.observed_checks(self.root, "run", "seal", "other")
        log.write_text("")
        with self.assertRaisesRegex(ValueError, "Evidence changed"):
            review.observed_checks(self.root, "run", "seal", "grader")
