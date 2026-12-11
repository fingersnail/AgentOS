import json
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from linux_guest import workload
from progress import progress


class LinuxCollectorTest(unittest.TestCase):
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
