import base64
import hashlib
import json
from pathlib import Path
import tempfile
import unittest

from q1.bundle_gateway import audit
from campaigns.rebuttal.replay_work import compare_files, digest, observe


class ReplayWorkTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.cell = Path(tmp.name) / "E6/model-io-demo-1-1"
        self.raw = self.cell / "raw"
        self.inputs = {("demo", "A"): dict(task="demo", bundle_sha256="input", script_sha256="script")}
        self.plan = dict(sha256="script", rounds=[{}], round_sha256=["turn"], logical_bytes=[4])
        self.arm("off", b"same", 20)
        self.arm("on", b"same", 10)

    def arm(self, side, content, elapsed):
        folder = self.raw / side / "data"
        folder.mkdir(parents=True, exist_ok=True)
        sha = hashlib.sha256(content).hexdigest()
        output = dict(sha256=sha, base64=base64.b64encode(content).decode())
        (folder / "gateway-outputs.json").write_text(json.dumps([dict(id=0, file=output)]))
        (folder / "logical-plans.json").write_text(json.dumps({"demo":self.plan}))
        call = dict(message="m", start_ns=2, status="complete", script_sha256="script",
                    logical_round=0, logical_sha256="turn", logical_tokens=1, target_ns=[1])
        (folder / "delay.jsonl").write_text(json.dumps(call) + "\n")
        row = dict(id=0, message="m", task="demo", answer_sha256=sha, file=dict(sha256=sha),
                   start_ns=1, end_ns=1+elapsed, session_status="complete", passed=False,
                   effective={"agentos.model_io":int(side == "on")})
        capture = dict(rows=[row], elf_sha256="elf", expected_http=1, actual_http=1, status="collected",
                       outputs_sha256=digest(folder / "gateway-outputs.json"), delay_sha256=digest(folder / "delay.jsonl"),
                       **self.inputs["demo", "A"])
        (folder / "capture.json").write_text(json.dumps(capture))

    def seal(self):
        files = {str(p.relative_to(self.raw)):[p.stat().st_mode, digest(p)]
                 for p in self.raw.rglob("*") if p.is_file()}
        seal = self.cell / "capture-seal.json"
        seal.write_text(json.dumps(dict(files=files)))
        return digest(seal)

    def test_original_rejection_does_not_hide_matching_replay_clocks(self):
        result = observe(self.cell, self.inputs, self.seal())
        self.assertEqual(result["status"], "matched")
        pair, = result["pairs"]
        self.assertEqual((pair["numerator_ns"], pair["denominator_ns"]), (20, 10))
        arm = self.raw / "on/data"
        rows = json.loads((arm / "capture.json").read_bytes())["rows"]
        with self.assertRaisesRegex(ValueError, "original checker"):
            audit(arm, rows, self.plan, 1)

    def test_different_results_and_missing_clock_proofs(self):
        self.arm("on", b"other", 10)
        result = observe(self.cell, self.inputs, self.seal())
        self.assertEqual(result["status"], "different delivery")
        self.assertEqual(result["pairs"][0]["different"], 1)
        self.assertEqual(compare_files({0:("a", None)}, {0:("b", None)})["clock_only"], 0)

    def test_tampered_wire_and_short_work(self):
        token = self.seal()
        (self.raw / "off/data/delay.jsonl").write_text("")
        with self.assertRaisesRegex(ValueError, "sealed receipt"):
            observe(self.cell, self.inputs, token)
        path = self.raw / "off/data/capture.json"
        capture = json.loads(path.read_bytes())
        capture.update(delay_sha256=digest(self.raw / "off/data/delay.jsonl"), actual_http=0)
        path.write_text(json.dumps(capture))
        with self.assertRaisesRegex(ValueError, "received 0 replies"):
            observe(self.cell, self.inputs, self.seal())
