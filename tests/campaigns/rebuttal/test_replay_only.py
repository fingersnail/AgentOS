"""No VM, classifier or credentials: exercise the two execution-only entry points."""
import json
from contextlib import ExitStack, nullcontext
from pathlib import Path
import sys
from tempfile import TemporaryDirectory
from types import SimpleNamespace
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[3]
sys.path[:0] = [str(ROOT / part) for part in ("tests", "tools", "tests/native-tools")]
import campaign
import paired
import phases


class ReplayOnly(unittest.TestCase):
    def test_terminal_input_without_grading_image(self):
        for exp, cell in (("E1", "case-A-1-none-1"), ("E6", "model-io-case")):
            args = campaign.parse_args(["--run-id", "test", "--experiment", exp, "--cell", cell,
                                        "--kernel", "stock", "--probe-kernel", "probe",
                                        "--native-tools", "--replay-only"])
            self.assertEqual(campaign.required_inputs(args), {"inventory", "cache"})
            self.assertTrue(campaign.terminal_cell(exp, cell))

    def test_no_queued_or_later_grade(self):
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            work, dest = root/"raw", root/"trial"
            work.mkdir()
            (work/"result.json").write_text("{}")
            phases.seal(dest, work, dict(sides=[], replay_only=True), True)
            self.assertEqual(json.loads((dest/"phase.json").read_text())["grading"], "disabled")
            with self.assertRaisesRegex(ValueError, "replay-only"):
                phases.score(dest, self.fail)
            self.assertFalse((dest/"score-attempts").exists())

    def test_campaign_reaches_only_capture(self):
        for exp, key, arms in (("E1", "task-A-1-none-1", [("pair", ["terminal"])]),
                               ("E6", "model-io-task", [("off", ["model_pair", "--", "tool"]),
                                                       ("on", ["model_pair", "--", "tool"])])):
            with TemporaryDirectory() as tmp, ExitStack() as stack:
                root = Path(tmp)
                (root/"kernel-build.json").write_text("{}")
                (root/"inventory").write_text("[]")
                args = campaign.parse_args(["--replay-only", "--run-id", "test", "--experiment", exp,
                                            "--kernel", str(root/"stock"), "--probe-kernel", str(root/"probe"),
                                            "--cache", tmp, "--inventory", str(root/"inventory"), "--cell", key])
                def stub(field, value):
                    return stack.enter_context(patch.object(campaign, field, return_value=value))
                stack.enter_context(patch.object(campaign.socket, "gethostname", return_value="gpusrv62"))
                stack.enter_context(patch.object(campaign.os, "sched_setaffinity"))
                stack.enter_context(patch.object(campaign, "RESULTS", root))
                stack.enter_context(patch.object(campaign, "grading_queue", side_effect=AssertionError))
                stack.enter_context(patch.object(campaign, "pair_evidence", side_effect=AssertionError))
                stub("identify", {"stock_elf_sha256": None})
                stub("source_revision", "snapshot")
                stub("qualified_points", [])
                stub("schedule", [(exp, key, arms)])
                stub("workspace", nullcontext(root))
                stub("prepare_home", root)
                stub("collection", nullcontext({}))
                stub("pinned", nullcontext())
                run = stub("monitored", 0)
                self.assertEqual(campaign.main(args), 0)
                self.assertEqual(len(run.call_args_list), len(arms))
                for call in run.call_args_list:
                    cmd = call.args[0]
                    self.assertEqual(cmd[cmd.index("--phase")+1], "capture")
                    self.assertNotIn("--grade-only", cmd)
                dest = root/"test"/exp/key
                self.assertEqual(json.loads((dest/"phase.json").read_text())["grading"], "disabled")
                self.assertEqual(json.loads((dest/"result.json").read_text())["status"], "recorded")

    def test_both_arms_even_after_collection_error(self):
        args = SimpleNamespace(replay_only=True)
        for index, order in enumerate((["original", "native"], ["native", "original"])):
            with TemporaryDirectory() as tmp, patch.object(paired, "allocation", return_value=nullcontext()), \
                    patch.object(paired, "invoke", side_effect=[124, 0]) as call, \
                    patch.object(paired, "review_pair", side_effect=AssertionError):
                record = paired.point(args, Path(tmp)/"pair", dict(group="test", width=1, delay="none", seed=17,
                                      memory_mib=4096), "input", {}, index)
                self.assertEqual([(x.args[2], x.args[3]) for x in call.call_args_list],
                                 [("collect", arm) for arm in order])
                self.assertEqual(record["collection"], dict(zip(order, [124, 0])))


if __name__ == "__main__":
    unittest.main()
