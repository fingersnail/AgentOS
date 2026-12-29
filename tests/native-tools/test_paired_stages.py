"""Offline checks of the comparison process and the boundary before grading."""
from hashlib import sha256
import json
import os
from pathlib import Path
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

from test_harness import fixture, store
from evidence import CheckerUnavailable, read, review
import paired
from q1 import grading


class Comparison(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.config = dict(width=1, cpus=[16, 17], group="16-17", memory_mib=512,
                           native="new", original="old", bundle_sha256="bundle",
                           script_sha256="sequence", delay="none", seed=17)

    def compact(self, native=False):
        arm = self.root / ("native" if native else "original")
        fixture(arm, native, self.config)
        for name in ("capture.json", "trial.json"):
            doc = read(arm / name)
            events = doc["rows"][0]["mechanisms"]["tool_audit"]["inputs"][0]
            for event in events:
                event["tool_id"] = 1 if event["tool"] == "work.declare_delivery" else 2
                if event["kind"] == "tool":
                    for field in ("state", "exit_code", "truncated"):
                        event.pop(field, None)
            store(arm / name, doc)
        return arm

    def test_original_transport_has_separate_process_receipts(self):
        arm = self.compact()
        review(arm, False, self.config)
        wire = arm / "tool-results.jsonl"
        rows = [json.loads(line) for line in wire.read_bytes().splitlines()]
        first = rows[1]
        result = json.loads(first["result"])
        for change in (dict(exit_code=1), dict(state="failed"), dict(exit_code=False),
                       dict(truncated=True), dict(success=False)):
            with self.subTest(change=change):
                body = json.dumps(dict(result, **change))
                first.update(result=body, result_bytes=len(body), result_sha256=sha256(body.encode()).hexdigest())
                wire.write_text("".join(json.dumps(r)+"\n" for r in rows))
                with self.assertRaises(ValueError):
                    review(arm, False, self.config)

    def test_no_partial_completion_or_native_downgrade(self):
        arm = self.compact()
        for name in ("capture.json", "trial.json"):
            doc = read(arm / name)
            doc["rows"][0]["mechanisms"]["tool_audit"]["inputs"][0][-1]["exit_code"] = 0
            store(arm / name, doc)
        with self.assertRaises(ValueError):
            review(arm, False, self.config)
        with self.assertRaises(ValueError):
            review(self.compact(native=True), True, self.config)

    def test_checker_start_failure_has_no_verdict(self):
        calls = []

        def check(content, stdout, stderr):
            calls.append(content)
            stderr.write(b"bwrap: loopback: Failed RTM_NEWADDR: Operation not permitted\n")
            return False, ""

        task = SimpleNamespace(name="participant", output="result", check_output=check)
        with patch.object(grading, "references", return_value={}):
            result = grading.assess(task, "answer", self.root, fixed=True)
        self.assertEqual(calls, ["answer"])
        self.assertEqual(result["attribution"], "checker_unavailable")
        self.assertFalse(result["passed"])
        self.assertIsNone(result["after_recheck"])
        self.assertIsNone(read(self.root / "check.json")["recheck"])

    def test_original_rejection_still_rechecked(self):
        task = SimpleNamespace(name="participant", output="result", check_output=lambda *_: (False, "wrong"))
        result = grading.assess(task, "answer", self.root)
        self.assertEqual(result["attribution"], "checker_rejected")
        self.assertIs(result["after_recheck"], False)

    def test_binding_and_vm_receipt(self):
        from campaigns.rebuttal.quality_check import image_identity
        from campaigns.rebuttal import checker_vm
        from contextlib import nullcontext
        from full_matrix import command

        arm = self.compact()
        image = self.root / "image"
        for f in ("grade-boot/kernel", "grade-boot/initrd", "grade-job/system.tar", "grade-job/check.sh"):
            (image / f).parent.mkdir(parents=True, exist_ok=True)
            (image / f).write_bytes(f.encode())
        digest = image_identity(image)
        args = SimpleNamespace(checker_image=image, checker_image_sha256=digest, checker_volume=None,
                               original="old", native="new", registration="reg", cache="cache", out=self.root)
        self.config.update(paired.checker_pins(args))
        argv = command(args, 2, 1, [1])
        self.assertEqual(argv[argv.index("--checker-image-sha256")+1], digest)
        receipt = arm / "offline-grading-resource.json"
        store(receipt, dict(checker_image_sha256=digest, acquired_ns=1, qemu_started_ns=2,
                            qemu_ended_ns=3, ended_ns=4))
        (arm / "offline-guest-exit").write_text("0")
        review(arm, False, self.config)
        (arm / "offline-guest-exit").write_text("1")
        with self.assertRaisesRegex(ValueError, "grading VM"):
            review(arm, False, self.config)
        store(receipt, dict(read(receipt), checker_image_sha256="other"))
        with self.assertRaisesRegex(ValueError, "grading VM"):
            review(arm, False, self.config)
        (image / "grade-job/check.sh").write_bytes(b"changed")
        with self.assertRaisesRegex(ValueError, "image changed"):
            paired.checker_pins(args)
        with patch("campaigns.rebuttal.slots.grade_lease", return_value=nullcontext((None, {}))), \
                patch.object(checker_vm, "run_reserved") as start:
            with self.assertRaisesRegex(ValueError, "changed before grading"):
                checker_vm.run(SimpleNamespace(image=image, image_sha256=digest, arm=arm))
            start.assert_not_called()
        args.checker_image_sha256 = None
        with self.assertRaisesRegex(ValueError, "both"):
            paired.checker_pins(args)

    def test_checker_failure_in_review(self):
        arm = self.compact()
        check = arm / "answers/0000-participant/check.json"
        grade = read(check)
        grade["first"].update(passed=False, checker_error="sandbox-start")
        store(check, grade)
        trial = read(arm / "trial.json")
        trial["rows"][0]["passed"] = False
        store(arm / "trial.json", trial)
        with self.assertRaises(CheckerUnavailable):
            review(arm, False, self.config)

    def test_selected_checker_is_exclusive_to_grading(self):
        args = SimpleNamespace(native="new", original="old", cache="cache", checker_volume="volume",
                               checker_image=self.root / "image", registration=None)
        self.config["checker_image_sha256"] = "d"*64
        self.config["plans"] = {"native": "n", "original": "o"}
        with patch.dict(os.environ, TMPDIR=str(self.root)), patch("paired.subprocess.run") as command:
            command.return_value.returncode = 124
            for arm in ("original", "native"):
                for phase in ("collect", "grade"):
                    directory = self.root / arm
                    rc = paired.invoke(args, self.config, phase, arm, directory, self.root / "bundle")
                    self.assertEqual(rc, 124)
                    argv = list(map(str, command.call_args.args[0]))
                    if phase == "grade":
                        self.assertEqual(Path(argv[2]).name, "checker_vm.py")
                        self.assertEqual(argv[argv.index("--capture-dir")+1], str(directory))
                        self.assertEqual(argv[argv.index("--kernel-sha")+1], self.config[arm])
                        self.assertEqual(argv[argv.index("--volume")+1], "volume")
                    else:
                        self.assertEqual(Path(argv[2]).name, "gateway.py")
                        self.assertNotIn("--image", argv)
            self.assertEqual(command.call_count, 4)
