"""Exercise the measurement launchers with ordinary child processes."""
import json
import os
from pathlib import Path
import runpy
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

from benchmarks.core import ROOT


class ProcessAccounting(unittest.TestCase):
    def test_waiting_tree_measures_zero_pss_for_an_unreaped_child(self):
        from q1.account import resident_bytes

        pid = os.fork()
        if pid == 0:
            os._exit(0)
        try:
            os.waitid(os.P_PID, pid, os.WEXITED | os.WNOWAIT)
            processes = []
            self.assertEqual(resident_bytes(pid, processes), 0)
            child, = processes
            self.assertEqual((child["pid"], child["rss_bytes"], child["pss_bytes"]), (pid, 0, 0))
        finally:
            os.waitpid(pid, 0)

    def test_live_process_with_unavailable_pss_keeps_the_partial_observation(self):
        from q1.account import proportional_memory
        from q1.coordination import waiting_grid

        with tempfile.TemporaryDirectory() as tmp:
            folder = Path(tmp)
            (folder / "stat").write_text("123 (waiting process) S 0 0\n")
            self.assertEqual(proportional_memory(folder, 0), (None, "S"))
            measured = dict(rss_bytes=8192, pss_bytes=None, processes=2, pss_processes=1,
                            pss_lower_bound_bytes=4096)
            with patch("q1.coordination.available_resources", return_value=(1<<30, None)), \
                    patch("q1.coordination.waiting_cli", return_value=measured):
                rows = [r for r in waiting_grid([1], folder, 1) if r["size"] == 1]
            self.assertEqual(len(rows), 2)
            for row in rows:
                self.assertEqual((row["status"], row["pss_bytes"], row["pss_lower_bound_bytes"]), ("PENDING", None, 4096))
                self.assertIn("1/2", row["reason"])

    def test_remote_placement_preserves_the_accounted_child(self):
        tools = ROOT / "tools"
        with patch.object(sys, "path", [str(tools), *sys.path]):
            launch_environment = runpy.run_path(str(tools / "qemu-placement.py"))["launch_environment"]
        with tempfile.TemporaryDirectory() as tmp:
            folder = Path(tmp)
            command = "qemu-system-x86_64"
            (folder / command).symlink_to(Path(__file__).with_name("qemu_account.py").resolve())
            runtime = str(tools / "remote-bin")
            usage = folder / "usage.json"
            search_path = os.pathsep.join((tmp, runtime, os.environ["PATH"]))
            with patch.dict(os.environ, PATH=search_path, AGENT_OS_VM_RESERVED="1",
                            AGENT_BENCH_EMULATOR=sys.executable, AGENT_BENCH_RUSAGE=str(usage)):
                env = launch_environment()
            self.assertEqual(shutil.which(command, path=env["PATH"]), str(folder / command))
            child = subprocess.check_output(
                [command, "-c", "import os; print(os.getpid())", "-accel", "kvm", "-m", "128M"],
                env=env, text=True, timeout=15,
            )
            record = json.loads(usage.read_text())
            self.assertEqual((record["pid"], record["accel"], record["memory_arg"]), (int(child), "kvm", "128M"))

    def test_sampled_tree_records_waiting_processes_and_terminal_rss(self):
        with tempfile.TemporaryDirectory() as tmp:
            folder = Path(tmp)
            (folder / "sample-wait").touch()
            usage = folder / "usage.json"
            # Wait for a measurement so a heavily loaded host cannot race the child's exit.
            child = ("import pathlib, sys, time\n"
                     "for attempt in range(500):\n"
                     "    if pathlib.Path(sys.argv[1]).is_file(): sys.exit(7)\n"
                     "    time.sleep(.01)\n"
                     "sys.exit(2)")
            proc = subprocess.run([sys.executable, ROOT/"tests/q1/account.py", usage,
                                   sys.executable, "-c", child, folder/"waiting.json"],
                                  env=dict(os.environ, Q1_WAIT_SAMPLE="1", Q1_RSS_SERIES="1"), timeout=15)
            self.assertEqual(proc.returncode, 7)
            row = json.loads(usage.read_bytes())
            self.assertEqual(row["sample_period_ns"], 10_000_000)
            self.assertGreater(row["peak_rss_bytes"], 0)
            timeline = json.loads((folder/"rss.json").read_bytes())
            self.assertEqual(len(timeline), row["rss_samples"] + 1)
            self.assertEqual(timeline[-1][1], 0)
            self.assertTrue(json.loads((folder/"waiting.json").read_bytes())["processes"])

    def test_blocking_wait_keeps_qemu_fields_and_signal_exit_code(self):
        with tempfile.TemporaryDirectory() as tmp:
            usage = Path(tmp)/"usage.json"
            args = [sys.executable, ROOT/"tests/benchmarks/qemu_account.py", "-c",
                    "import os, signal; os.kill(os.getpid(), signal.SIGTERM)",
                    "-machine", "q35,accel=kvm", "-accel", "tcg", "-m", "128M"]
            proc = subprocess.run(args, env=dict(os.environ, AGENT_BENCH_EMULATOR=sys.executable,
                                                 AGENT_BENCH_RUSAGE=str(usage)), timeout=15)
            self.assertEqual(proc.returncode, 143)
            row = json.loads(usage.read_bytes())
            self.assertEqual((row["accel"], row["memory_arg"]), ("tcg", "128M"))
            self.assertGreater(row["wall_ns"], 0)
            self.assertGreater(row["pid"], 0)
            self.assertGreater(row["peak_rss_bytes"], 0)
            self.assertGreaterEqual(row["user_ns"] + row["system_ns"], 0)
