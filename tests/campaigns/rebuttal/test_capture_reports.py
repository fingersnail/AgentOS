"""Local failure paths for paired capture and the isolated recovery probe."""
import json
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile
import unittest
from types import SimpleNamespace
from unittest.mock import patch

from campaigns.rebuttal import failure_review as review
from campaigns.rebuttal.phases import inventory
import q1_motivation


class CaptureReports(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.data = Path(tmp.name)

    def test_failed_wire_keeps_actual_traffic_and_lane_outcomes(self):
        ext = Path(__file__).resolve().parents[3] / "tools/linux-ext"
        with patch.object(sys, "path", [str(ext), *sys.path]):
            audit = runpy.run_path(str(ext / "terminal-series.py"))["audit_capture"]
            dest = self.data / "round-1"
            raw = dest / "guest/raw"
            raw.mkdir(parents=True)
            cell = dest / "guest/cells/example"
            cell.mkdir(parents=True)
            (self.data / "logical-plans.json").write_text(json.dumps({"t": {"rounds": [0, 1]}}))
            rows = [dict(session=0, task="t", completed=True, model_calls=2),
                    dict(session=1, task="t", error="private data", passed=False)]
            (raw / "example.json").write_text(json.dumps(dict(requested=2, sessions=rows)))
            (cell / "delay.jsonl").write_text('{"status":"complete"}\n' * 3)
            with patch("q1.delay_audit.audit_calls", side_effect=ValueError("short wire")):
                result = audit(dest, "none", 0, ["codex"])
        self.assertEqual(result["collect_rc"], 0)
        self.assertFalse(result["wire_verified"])
        self.assertEqual(result["wire_error"], "short wire")
        self.assertEqual(result["calls"], 0)
        row = result["client_cells"]["example"]
        self.assertEqual((row["completed"], row["errors"]), (1, 1))
        self.assertEqual((row["wire"]["actual"], row["wire"]["planned"]), (3, 4))
        self.assertNotIn("private data", json.dumps(result))

    def stall(self, started=False):
        data = self.data / "raw/pair/data"
        data.mkdir(parents=True)
        (data.parent / "run-stall.json").write_text(
            json.dumps(dict(stage="run", cause="no progress", elapsed_s=12, idle_s=10)))
        (data.parent / "receipt.json").write_text(
            json.dumps(dict(experiment="E1", key=self.data.name, capture_exit_code=124, exit_code=124)))
        if started:
            p = data / "linux/round-1/guest/cells/sample/host-events.jsonl"
            p.parent.mkdir(parents=True)
            p.write_text('{"trial":"sample","phase":"start","ack":true}\n')
            (data / "steps.json").write_text(json.dumps([
                dict(side="gateway", phase="collect-only", rc=0, started_ns=1, ended_ns=2)]))
        path = self.data / "capture-seal.json"
        path.write_text(json.dumps(dict(files=inventory(self.data / "raw"))))
        return review.Seal(self.data, review.digest(path))

    def test_normal_collection_preserves_verified_calls(self):
        ext = Path(__file__).resolve().parents[3] / "tools/linux-ext"
        with patch.object(sys, "path", [str(ext), *sys.path]):
            audit = runpy.run_path(str(ext / "terminal-series.py"))["audit_capture"]
            (self.data / "guest/cells/example").mkdir(parents=True)
            raw = self.data / "guest/raw"
            raw.mkdir(parents=True)
            (raw / "example.json").write_text(json.dumps(dict(
                requested=1, sessions=[dict(session=0, completed=True, model_calls=1)])))
            with patch("q1.delay_audit.audit_calls", return_value=([{}], {})):
                result = audit(self.data, "none", 0, ["codex"])
        self.assertTrue(result["wire_verified"])
        self.assertEqual(result["calls"], 1)
        self.assertEqual(result["client_cells"]["example"]["completed"], 1)

    def test_stall_after_first_arm(self):
        seal = self.stall(started=True)
        self.assertFalse(review.interrupted_gateway(seal))
        cause, detail = review.capture_details(self.data, "run", seal, [], [])
        self.assertEqual(cause, "pair capture stalled")
        self.assertEqual(detail["finished_exits"], {"gateway": 0})
        self.assertEqual(detail["linux_starts"], ["sample"])
        self.assertEqual(detail["linux_ends"], [])
        (seal.root / "pair/data/steps.json").write_text("[]")
        with self.assertRaises(ValueError):
            review.capture_details(self.data, "run", seal, [], [])

    def test_stall_before_any_exit(self):
        seal = self.stall()
        self.assertTrue(review.interrupted_gateway(seal))
        arm = dict(timeout=0, duplicates=0, observer_error="timeout after 10s")
        cause, detail = review.capture_details(self.data, "run", seal, [arm], [])
        self.assertEqual(cause, "batch observer timeout")
        self.assertEqual(detail["finished_exits"], {})
        self.assertEqual(detail["linux_starts"], [])
        (seal.root / "pair/receipt.json").write_text("{}")
        with self.assertRaises(ValueError):
            review.interrupted_gateway(seal)

    def test_isolation_errors_are_distinct_and_redacted(self):
        errors = ["bwrap: Creating new namespace failed: Operation not permitted",
                  "bwrap: Can't find source path /private/fixture", "unknown /private/fixture"]
        with patch("shutil.which", return_value="/usr/bin/bwrap"), patch("subprocess.run", side_effect=[
                subprocess.CompletedProcess([], 1, "", err) for err in errors]):
            rows = q1_motivation.recovery(SimpleNamespace(seed=0, blocks=1, work=1, repeat=1))["recovery"]
        self.assertEqual([r["status"] for r in rows], ["FAIL"] * 3)
        self.assertEqual(len({r["reason"] for r in rows}), 3)
        self.assertNotIn("/private", str(rows))
