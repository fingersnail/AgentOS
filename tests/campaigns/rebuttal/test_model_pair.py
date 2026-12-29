import contextlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

import checker_vm
import model_pair
from campaigns.rebuttal import slots
from campaigns.rebuttal.checker_fixture import write_checker_bundle


class ReplayEntryTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.data = self.root / "arm/data"
        self.image = self.root / "image"
        bundle = self.root / "bundle"
        cache = self.root / "cache"
        for directory in (self.data, self.image / "grade-job", bundle, cache / "verifier"):
            directory.mkdir(parents=True)
        for name in ("system.tar", "check.sh"):
            (self.image / "grade-job" / name).touch()
        (self.data / "capture.json").write_text("{}")
        (self.root / "kernel").write_bytes(b"kernel")
        bundle_sha = write_checker_bundle(bundle, "reference_solution", outputs=["/app/answer"], checker=(
            b"from pathlib import Path\nimport sys\n"
            b"sys.exit(0 if Path(sys.argv[1]).read_text() == 'accepted' else 23)\n"))
        self.command = ["replay", "--out", str(self.data), "--cache", str(cache),
                        "--bundle", str(bundle), "--sha256", bundle_sha, "--width", "1",
                        "--kernel", str(self.root / "kernel")]

    def test_original_checker_launch_and_exit(self):
        original_popen = subprocess.Popen

        def launch(command, **kwargs):
            if Path(command[0]).name != "qemu-system-x86_64":
                return original_popen(command, **kwargs)
            shares = {}
            for arg in command:
                if isinstance(arg, str) and arg.startswith("local,path="):
                    options = dict(item.split("=", 1) for item in arg.split(",")[1:])
                    shares[options["mount_tag"]] = Path(options["path"])
            job, arm = shares["job"], shares["results"]
            self.assertEqual((job / "grade-in-guest.py").read_bytes(), Path(checker_vm.__file__).read_bytes())
            self.assertEqual(json.loads((job / "input.json").read_bytes())["width"], 1)
            oracle = json.loads((job / "bundle/bundle.json").read_bytes())["oracle"]["/tests/test_outputs.py"]
            # The transport runs the one-file checker and forwards its process status through the guest exit file.
            return original_popen(["sh", "-c", '"$1" -B "$2" "$3/data/answer"; echo "$?" > "$3/guest-exit"',
                                   "transport", sys.executable, job / "bundle/blobs" / oracle, arm], **kwargs)

        cases = [
            ([], [], model_pair.DEFAULT_CELL_TIMEOUT, "accepted", 0),
            ([], ["--timeout", "180"], 180, "rejected", 23),
            (["--checker-timeout", "27"], [], 27, "rejected", 23),
            (["--checker-timeout", "42"], ["--timeout=9"], 42, "accepted", 0),
        ]
        with (tempfile.TemporaryFile() as lease,
              patch.object(slots, "kit", return_value=self.root),
              patch.object(slots, "grade_lease", side_effect=lambda _: contextlib.nullcontext((lease, {"vm_mib": 1}))),
              patch.object(subprocess, "check_output", return_value=b"tests/campaigns/rebuttal/checker_vm.py\0"),
              patch.object(subprocess, "Popen", side_effect=launch),
              patch.object(model_pair, "grade_vm", wraps=checker_vm.run) as checker):
            for outer, inner, timeout, answer, status in cases:
                with self.subTest(outer=outer, inner=inner), patch.dict(os.environ, {"TMPDIR": str(self.root)}):
                    checker.reset_mock()
                    if not outer and not inner:
                        os.environ.pop("TMPDIR")
                    (self.data / "answer").write_text(answer)
                    (self.data.parent / "guest-exit").unlink(missing_ok=True)
                    rc = model_pair.main(["--phase", "grade", "--image", str(self.image), *outer,
                                          "--", *self.command, *inner])
                    self.assertEqual(rc, status)
                    self.assertEqual(int((self.data.parent / "guest-exit").read_text()), status)
                    checker.assert_called_once()
                    self.assertEqual(checker.call_args.args[0].timeout, timeout)

    def test_inner_vm_timeout_retains_partial_progress_and_reports_timeout(self):
        partial = self.data / "answers/0000-task/check.json"
        partial.parent.mkdir(parents=True)
        verdict = b'{"first":{"passed":true}}'

        def wait(timeout=None):
            if timeout is None:
                return -9
            self.assertEqual(timeout, 27)
            partial.write_bytes(verdict)
            raise subprocess.TimeoutExpired("checker", timeout)

        with (tempfile.TemporaryFile() as lease,
              patch.object(slots, "kit", return_value=self.root),
              patch.object(slots, "grade_lease", return_value=contextlib.nullcontext((lease, {"vm_mib": 1}))),
              patch.object(subprocess, "check_output", return_value=b"tests/campaigns/rebuttal/checker_vm.py\0"),
              patch.object(subprocess, "Popen") as launch):
            proc = launch.return_value.__enter__.return_value
            proc.pid = os.getpid()
            proc.wait.side_effect = wait
            proc.poll.return_value = None
            rc = model_pair.main(["--phase", "grade", "--image", str(self.image),
                                  "--checker-timeout", "27", "--", *self.command])
            self.assertEqual(rc, 124)
            proc.kill.assert_called_once()
            self.assertEqual(proc.wait.call_count, 2)
        self.assertEqual(partial.read_bytes(), verdict)
        self.assertFalse((self.data.parent / "guest-exit").exists())
        resource = json.loads((self.data.parent / "grading-resource.json").read_bytes())
        self.assertEqual(resource["qemu_timeout_s"], 27)
        self.assertIn("qemu_ended_ns", resource)

    def test_checker_vm_obeys_enclosing_deadline(self):
        # Independent VM cap is 27 s. A previous arm can have used the rest.
        for left in (-1, 5):
            with (self.subTest(remaining=left), tempfile.TemporaryFile() as lease,
                  patch.object(slots, "kit", return_value=self.root),
                  patch.object(slots, "grade_lease", return_value=contextlib.nullcontext((lease, {"vm_mib": 1}))),
                  patch.object(subprocess, "check_output", return_value=b"tests/campaigns/rebuttal/checker_vm.py\0"),
                  patch.dict(os.environ, REBUTTAL_GRADE_DEADLINE_NS=str(time.monotonic_ns() + left * 10**9)),
                  patch.object(subprocess, "Popen") as launch):
                proc = launch.return_value.__enter__.return_value
                proc.pid = os.getpid()
                proc.poll.return_value = None
                proc.wait.side_effect = [subprocess.TimeoutExpired("checker", left), -9]
                rc = model_pair.main(["--phase", "grade", "--image", str(self.image),
                                      "--checker-timeout", "27", "--", *self.command])
                self.assertEqual(rc, 124)
                if left < 0:
                    launch.assert_not_called()
                else:
                    timeout = proc.wait.call_args_list[0].kwargs["timeout"]
                    self.assertGreater(timeout, 0)
                    self.assertLessEqual(timeout, left)
                    proc.kill.assert_called_once()
                    self.assertEqual(proc.wait.call_count, 2)
                resource = json.loads((self.data.parent / "grading-resource.json").read_bytes())
                self.assertNotIn("qemu_timeout_s", resource)
                self.assertEqual(resource["cell_timeout"], "before-launch" if left < 0 else "waiting")


    def test_capture_arguments_and_failure_are_preserved(self):
        for options in ([], ["--timeout", "9"]):
            inner = [*self.command, *options]
            with (self.subTest(options=options), patch.object(subprocess, "call", return_value=13) as capture,
                  patch.object(model_pair, "grade_vm") as checker):
                rc = model_pair.main(["--phase", "capture", "--checker-timeout", "42",
                                      "--image", str(self.image), "--", *inner])
                self.assertEqual(rc, 13)
                capture.assert_called_once_with([*inner, "--collect-only"])
                checker.assert_not_called()


if __name__ == "__main__":
    unittest.main()
