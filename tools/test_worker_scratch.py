"""Exercise the worker's directory policy without using the live volume."""
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import worker_scratch as scratch


class WorkerScratchTests(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        self.root = Path(work.name).resolve()
        self.base = self.root / f".scratch-{os.getuid()}"
        for name, value in (("RESULTS", self.root), ("on_worker", lambda: True)):
            change = patch.object(scratch, name, value)
            change.start()
            self.addCleanup(change.stop)

    def test_non_worker_keeps_caller_defaults(self):
        with patch.object(scratch, "on_worker", return_value=False):
            self.assertIsNone(scratch.parent())
            self.assertEqual(scratch.parent("/tmp"), "/tmp")
            with scratch.workspace("campaign-", default=self.root) as work:
                self.assertEqual(work.parent, self.root)
            self.assertFalse(work.exists())
            self.assertFalse(self.base.exists())

    def test_unsafe_base_cannot_redirect_work_or_fall_back(self):
        self.base.symlink_to(self.root)
        with self.assertRaises(PermissionError):
            scratch.parent()
        self.base.unlink()
        self.base.mkdir()
        self.base.chmod(0o755)
        with self.assertRaises(PermissionError):
            scratch.parent()

    def test_unique_work_and_failure_evidence(self):
        with scratch.workspace("score-") as first:
            self.assertEqual(first.parent, self.base)
            self.assertEqual(self.base.stat().st_mode & 0o777, 0o700)
            with self.assertRaisesRegex(ValueError, "archive"):
                with scratch.workspace("score-") as second:
                    self.assertNotEqual(first, second)
                    (second / "receipt").touch()
                    raise ValueError("archive")
        self.assertFalse(first.exists())
        self.assertTrue((second / "receipt").is_file())

    def test_failure_retains_diagnostics_results_and_exit_code(self):
        job = scratch.parent() / "job"
        job.mkdir(mode=0o700)
        (job / "src/tests").mkdir(parents=True)
        code = """
from pathlib import Path
import os, sys, tempfile
tmp = Path(tempfile.gettempdir())
assert tmp == Path(os.environ['TEMP']) == Path(os.environ['TMP'])
target = Path(os.environ['CARGO_TARGET_DIR'])
assert target.parent == tmp.parent == Path(os.environ['XDG_CACHE_HOME']).parent
(target / 'release').mkdir()
(target / 'qemu-exit').mkdir()
(target / 'qemu-exit/failure.json').touch()
(tmp / 'trace').touch()
(tmp.parent / 'src/tests/results/report').touch()
sys.exit(23)
"""
        self.assertEqual(scratch.run(job, [sys.executable, "-c", code], mirror=True), 23)
        for path in ("target/qemu-exit/failure.json", "tmp/trace", "results/report", "exit-status"):
            self.assertTrue((job / path).is_file())
        for path in ("target/release", "cache"):
            self.assertFalse((job / path).exists())

    def test_success_keeps_new_output_in_mirror(self):
        job = scratch.parent() / "job"
        job.mkdir(mode=0o700)
        (job / "src").mkdir(mode=0o700)
        output = job / "src/artifact"
        self.assertEqual(scratch.run(job, ["touch", str(output)], mirror=True), 0)
        self.assertTrue(output.is_file())
        for name in ("cache", "target", "tmp"):
            self.assertFalse((job / name).exists())

    def test_result_link_does_not_dirty_a_sealed_adapter(self):
        job = scratch.parent() / "job"
        job.mkdir(mode=0o700)
        src = job / "src"
        src.mkdir(mode=0o700)
        (src / "tests").mkdir()
        subprocess.run(["git", "init", "-q", src], check=True)
        (src / ".git/info/exclude").write_text("/target\n/tests/results/\n")
        command = ["bash", "-ec", 'cd "$1"; test -L tests/results; test -z "$(git status --porcelain)"; '
                   'touch unexpected; test "$(git status --porcelain)" = "?? unexpected"', "test", str(src)]
        self.assertEqual(scratch.run(job, command, mirror=True), 0)
