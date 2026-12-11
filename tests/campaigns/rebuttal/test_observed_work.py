import csv
import json
from pathlib import Path
import tempfile
import unittest

from campaigns.rebuttal.observed_work import review
from repro import digest_file


class TraceWorkTest(unittest.TestCase):
    def test_compares_logical_work_and_preserves_short_or_failed_arms(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            arms = [("guest", []), ("linux", [])]

            def arm(side, done, wall, rc):
                folder = root / side
                data = folder / ("data/run" if side == "guest" else "data")
                data.mkdir(exist_ok=True, parents=True)
                trial = data / ("trials.csv" if side == "guest" else "trial.csv")
                with trial.open("w") as stream:
                    values = dict(expected_turns=3, completed=done, wall_ns=wall, input_tokens=8, output_tokens=2,
                                  calls=4 if side == "guest" else 5, workload_sha256="same-plan", status="MEASURED")
                    writer = csv.DictWriter(stream, values)
                    writer.writeheader()
                    writer.writerow(values)
                check = data / "model-check.json"
                check.write_text(json.dumps(dict(expected=4, missing=0, duplicate=0, wrong=0)))
                (folder / "receipt.json").write_text(json.dumps(dict(experiment="E3", key="trace", side=side,
                    status="failed" if rc else "complete", exit_code=rc, evidence={
                        str(f.relative_to(folder)): digest_file(f) for f in (trial, check)})))

            def result():
                return review(root, "E3", "trace", arms, [0], {"status": "complete"})

            arm("guest", 3, 200, 0)
            arm("linux", 3, 300, 0)
            status, _, rows, _ = result()
            self.assertEqual(status, "complete")
            self.assertEqual(rows[1]["relative_to_guest"], 1.5)
            arm("linux", 2, 100, 0)
            status, reason, rows, _ = result()
            self.assertEqual(status, "incomplete-work")
            self.assertIn("2/3", reason)
            self.assertNotIn("relative_to_guest", rows[1])
            arm("linux", 2, 100, 124)
            self.assertIsNone(result())


class RecoveryWorkTest(unittest.TestCase):
    def test_guest_recovery_measures_each_registered_fault_once(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            folder = root / "linux"
            table = folder / "data/run/recovery.csv"
            table.parent.mkdir(parents=True)
            rows = ["0,command,MEASURED,10", "0,dependency,MEASURED,12", "0,file,MEASURED,16"]

            def run(observed):
                table.write_text("trial,failure,status,after_failure_ns\n" + "\n".join(observed) + "\n")
                (folder / "receipt.json").write_text(json.dumps(dict(experiment="E0", key="recovery-guest",
                    side="linux", status="complete", exit_code=0, evidence={"data/run/recovery.csv": digest_file(table)})))
                return review(root, "E0", "recovery-guest", [("linux", ["--repeat", "1"])], [0], {"status": "complete"})

            status, _, samples, _ = run(rows)
            self.assertEqual(status, "complete")
            self.assertEqual([r["value"] for r in samples], [10, 12, 16])
            self.assertEqual(run(rows[:2])[0], "incomplete-work")
            self.assertEqual(run([rows[0], rows[0], rows[2]])[0], "incomplete-work")
            self.assertEqual(run([*rows[:2], rows[2].replace("MEASURED", "FAIL")])[0], "collection-failed")
