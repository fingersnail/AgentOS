import json
import os
from contextlib import ExitStack
from pathlib import Path
import resource
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

from linux_guest import workload
from progress import progress


class LinuxCollectorTest(unittest.TestCase):
    def test_waiting_collector_can_open_more_files_than_each_cli(self):
        from baselines import q1_relay
        from q1.coordination import collector_file_limits

        soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
        if hard != resource.RLIM_INFINITY and hard < 128:
            self.skipTest("test needs a hard limit of at least 128 descriptors")
        try:
            resource.setrlimit(resource.RLIMIT_NOFILE, (64, hard))
            with collector_file_limits() as lane_limit, ExitStack() as files:
                for _ in range(80):
                    files.enter_context(open(os.devnull, "rb"))
                limit = subprocess.check_output(
                    [sys.executable, "-B", q1_relay.__file__, "--nofile", str(lane_limit), "0",
                     sys.executable, "-c", "import resource; print(resource.getrlimit(resource.RLIMIT_NOFILE)[0])"],
                    text=True,
                )
                self.assertEqual(int(limit), 64)
            self.assertEqual(resource.getrlimit(resource.RLIMIT_NOFILE), (64, hard))
        finally:
            resource.setrlimit(resource.RLIMIT_NOFILE, (soft, hard))

    def test_recovery_runs_the_recovery_driver(self):
        with tempfile.TemporaryDirectory() as tmp, patch("linux_guest.subprocess.call", return_value=7) as child:
            self.assertEqual(workload({"experiment": "E0", "side": "recovery", "repeat": 3}, Path(tmp)), 7)
            command, = child.call_args.args
            self.assertEqual(command[3:], ["recovery", "--out", Path(tmp), "--repeat", "3"])
            self.assertEqual(child.call_args.kwargs, {})

    def test_completed_waiting_rounds_reach_the_host_before_data_copy(self):
        import q1_motivation

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            arm = root / "arm"
            arm.mkdir()
            rounds = arm / "waiting-rounds.jsonl"
            with rounds.open("xb") as stream:
                self.assertEqual(progress(arm / "data"), {})

                def run_driver(command, pass_fds):
                    self.assertEqual(pass_fds, (stream.fileno(),))
                    return q1_motivation.main([str(arg) for arg in command[3:]])

                spec = dict(experiment="E0", side="waiting", counts=[1], timeout=7, repeat=2)
                with (patch.dict(os.environ, {"WAITING_ROUND_FD": str(stream.fileno())}),
                      patch("linux_guest.subprocess.call", side_effect=run_driver),
                      patch.object(q1_motivation, "waiting_grid", return_value=[{"status": "MEASURED"}]) as grid):
                    self.assertEqual(workload(spec, root / "guest"), 0)
                self.assertEqual([(c.args[0], c.args[2]) for c in grid.call_args_list], [([1], 7), ([1], 7)])
            events = [json.loads(line) for line in rounds.read_text().splitlines()]
            self.assertEqual([(e["trial"], e["observations"]) for e in events], [(1, 1), (2, 2)])
            self.assertEqual(set(progress(arm / "data")), {"../waiting-rounds.jsonl"})


if __name__ == "__main__":
    unittest.main()
