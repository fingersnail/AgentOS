"""Short local processes only. No batch, leases or VM."""
import ctypes
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
from tempfile import TemporaryDirectory
import time
import unittest
from unittest.mock import patch

import progress


class WatchTest(unittest.TestCase):
    def setUp(self):
        temp = TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.work = Path(temp.name)
        (self.work / "data").mkdir()

    def watch(self, body, *, stage="run", limit=5, idle=5, env=None):
        return progress.monitored([sys.executable, "-c", body], self.work, stage, env or {}, self.work, idle, limit)

    def test_exit_codes_without_a_timeout(self):
        for rc in (0, 23):
            self.assertEqual(self.watch(f"raise SystemExit({rc})"), rc)
        self.assertFalse((self.work / "run-stall.json").exists())

    def test_budget_spent_in_setup_cannot_launch(self):
        # Represent an expensive initial snapshot without touching a real job.
        sample = progress.progress
        def slow(*args):
            time.sleep(0.05)
            return sample(*args)
        with (patch.object(progress, "progress", slow),
              patch.object(progress.subprocess, "Popen", wraps=progress.subprocess.Popen) as launch):
            self.assertEqual(self.watch("pass", stage="grade", limit=0.02), 124)
            launch.assert_not_called()
        self.assertEqual(json.loads((self.work / "grade-stall.json").read_bytes())["processes"], [])

    def test_checker_inherits_the_remaining_budget(self):
        deadline = time.monotonic_ns() + 3_000_000_000
        env = {"REBUTTAL_GRADE_DEADLINE_NS": str(deadline)}
        for data in (env, {}):
            before = time.monotonic_ns()
            rc = self.watch("import os; print(os.environ.get('REBUTTAL_GRADE_DEADLINE_NS', '0'))",
                            stage="grade", env=data)
            self.assertEqual(rc, 0)
            observed = int((self.work / "grade.log").read_text())
            if data:
                self.assertEqual(observed, deadline)
            else:
                self.assertGreaterEqual(observed, before + 5_000_000_000)
                self.assertLessEqual(observed, time.monotonic_ns() + 5_000_000_000)

    def test_capture_idle_timeout(self):
        self.assertEqual(self.watch("import time; time.sleep(5)", idle=0.2), 124)
        self.assertEqual(json.loads((self.work / "run-stall.json").read_bytes())["cause"], "no progress")

    def test_stop_even_if_progress_scan_fails(self):
        with patch.object(progress, "progress", side_effect=[{}, OSError("failed scan")]):
            with self.assertRaisesRegex(OSError, "failed scan"):
                self.watch("import time; time.sleep(1.5); open('late', 'w').close()", idle=0.2)
        self.assertFalse((self.work / "late").exists())

    def test_reap_detached_descendant_after_timeout(self):
        # Make any orphan observable by this test even with a slow system reaper.
        prctl = ctypes.CDLL(None, use_errno=True).prctl
        old = ctypes.c_int()
        self.assertEqual(prctl(37, ctypes.byref(old), 0, 0, 0), 0)
        self.assertEqual(prctl(36, 1, 0, 0, 0), 0)
        pid = self.work / "child"
        cmd = ("import os,signal,time; signal.signal(signal.SIGTERM,signal.SIG_IGN); "
               "open('child','w').write(str(os.getpid())); time.sleep(20)")
        try:
            self.assertEqual(self.watch(f"import subprocess,sys; subprocess.run([sys.executable,'-c',{cmd!r}],"
                                        "start_new_session=True)", stage="grade", limit=0.5), 124)
            self.assertFalse(Path("/proc", pid.read_text()).exists())
            self.assertEqual(json.loads((self.work / "grade-stall.json").read_bytes())["cause"], "maximum elapsed")
        finally:
            if pid.exists():
                child = int(pid.read_text())
                try:
                    if os.waitpid(child, os.WNOHANG)[0] == 0:
                        os.kill(child, signal.SIGKILL)
                        os.waitpid(child, 0)
                except ChildProcessError:
                    pass
            prctl(36, old.value, 0, 0, 0)

    def test_reaper_scope_leaves_sibling_alone(self):
        # In a fresh monitor, exercise adoption without a preexisting subreaper.
        code = """
import ctypes, json, os, subprocess, sys
from pathlib import Path
from progress import monitored

libc = ctypes.CDLL(None)
def mode():
    current = ctypes.c_int()
    assert libc.prctl(37, ctypes.byref(current), 0, 0, 0) == 0
    return current.value

assert mode() == 0
with subprocess.Popen([sys.executable, "-c", "import time; time.sleep(10)"]) as sibling:
    try:
        child = "import os,time; open('orphan', 'w').write(str(os.getpid())); time.sleep(10)"
        worker = f"import subprocess,sys; subprocess.run([sys.executable,'-c',{child!r}],start_new_session=True)"
        assert monitored([sys.executable, "-c", worker], Path.cwd(), "run", {}, Path.cwd(), 3, .5) == 124
        assert mode() == 0 and sibling.poll() is None
        assert not Path("/proc", Path("orphan").read_text()).exists()
    finally:
        sibling.terminate()
"""
        subprocess.run([sys.executable, "-B", "-c", code], cwd=self.work, check=True, timeout=12,
                       env=dict(os.environ, PYTHONPATH=os.pathsep.join(
                           (str(Path(__file__).resolve().parent), str(Path(__file__).resolve().parents[2])))))


if __name__ == "__main__":
    unittest.main()
