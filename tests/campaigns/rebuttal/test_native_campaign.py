"""Native terminal collection must survive registration, selection and grading."""
import json
from pathlib import Path
import tempfile
import unittest

import campaign
import freeze
from schedule import required_inputs, require_native_arms, schedule


class NativeCampaign(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.stock, self.probe = self.root / "stock", self.root / "probe"
        self.stock.write_bytes(b"one")
        self.probe.write_bytes(b"two")
        self.args = ["--run-id", "unit", "--kernel", str(self.stock), "--probe-kernel", str(self.probe)]
        (self.root / "bundle.json").write_text("{}")
        self.points = [("test", "recorded", "A", self.root, "0"*64, self.root / "checker.img")]

    def test_images_are_not_interchangeable(self):
        path = self.root / "build.json"
        stock, probe = freeze.build_commands(True)
        record = dict(stock_command=stock, probe_command=probe, execution="native-tools",
                      kernel_commit="a"*40, stock_elf_sha256=freeze.digest(self.stock),
                      probe_elf_sha256=freeze.digest(self.probe))
        path.write_text(json.dumps(record))
        self.assertEqual(freeze.identify(self.stock, self.probe, path, native_tools=True)["execution"], "native-tools")
        with self.assertRaises(ValueError):
            freeze.identify(self.stock, self.probe, path)
        record["probe_command"] = freeze.build_commands(False)[1]
        path.write_text(json.dumps(record))
        with self.assertRaises(ValueError):
            freeze.identify(self.stock, self.probe, path, native_tools=True)

    def test_event_order_and_genuine_negative_result(self):
        from q1.native_launch import verify_events
        plan = {"execution": "native-tools", "guest": [[["native_run", []]]]}
        calls = [{"kind": "tool-call", "tool": "native_run"},
                 {"kind": "tool", "tool": "native_run", "success": False}]
        row = {"id": 0, "mechanisms": {"tool_audit": {"serial_complete": True, "inputs": [calls]}}}
        verify_events(plan, [row])
        calls.reverse()
        with self.assertRaises(ValueError):
            verify_events(plan, [row])
        calls.reverse()
        calls[0]["tool"] = "shell_run"
        with self.assertRaises(ValueError):
            verify_events(plan, [row])

    def test_live_quality_is_never_scheduled(self):
        with self.assertRaisesRegex(ValueError, "frozen"):
            required_inputs(campaign.parse_args([*self.args, "--native-tools", "--experiment", "E2"]))

    def test_both_sides_of_ablation_keep_the_tool_policy(self):
        for exp, cell in [("E1", "test-A-1-none-1"), ("E6", "model-io-test-128-1")]:
            with self.subTest(exp=exp):
                args = campaign.parse_args([*self.args, "--native-tools", "--experiment", exp, "--cell", cell])
                (_, _, arms), = schedule(args, self.points)
                self.assertEqual(len(arms), 1 if exp=="E1" else 2)
                for _, argv in arms:
                    self.assertIn("--native-tools", argv)
                    self.assertIn("--tool-volume", argv)
                    if exp == "E6":
                        self.assertIn("--native-isolation", argv)
                        self.assertGreater(argv.index("--native-tools"), argv.index("--"))
                arms[-1][1].remove("--native-tools")
                with self.assertRaises(ValueError):
                    require_native_arms(exp, cell, arms)
                args.native_tools = False
                (_, _, legacy), = schedule(args, self.points)
                self.assertFalse(any("--native-tools" in argv for _, argv in legacy))

    def test_effect_traces_are_not_counted_as_terminal_launches(self):
        args = campaign.parse_args([*self.args, "--native-tools", "--experiment", "E3",
                                    "--publication", str(self.root), "--cell", "1723-codex"])
        (_, _, arms), = schedule(args, [])
        self.assertFalse(any("--native-tools" in argv for _, argv in arms))


if __name__ == "__main__":
    unittest.main()
