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

    def test_poll_must_follow_its_native_job_in_the_same_lane(self):
        from q1.native_launch import verify_events
        plan = {"execution": "native-tools", "guest": [[["native_run", []]], [["file_write", []]]],
                "terminal_observations": ["0/0"]}
        events = [{"kind": kind, "tool": tool} for tool in ("native_run", "shell_output", "file_write")
                  for kind in ("tool-call", "tool")]
        row = dict(id=0, message="m", mechanisms=dict(tool_audit=dict(serial_complete=True, inputs=[events])))
        page = dict(round=0, index=0, kind="shell_output", activity="native-job_" + "b"*32,
                    output="native-output_" + "b"*32)
        call = dict(message="m", shell_control=page)
        verify_events(plan, [row], [call])
        for invalid in ([], [call, call], [dict(call, message="other")],
                        [dict(call, shell_control=dict(page, activity="activity_" + "b"*32))],
                        [dict(call, shell_control=dict(page, output="native-output_" + "c"*32))]):
            with self.assertRaises(ValueError):
                verify_events(plan, [row], invalid)
        row["mechanisms"]["tool_audit"]["inputs"].append([])
        with self.assertRaises(ValueError):
            verify_events(plan, [row], [call])

    def test_native_expansion_only_schedules_registered_modes(self):
        args = campaign.parse_args([*self.args, "--native-tools", "--experiment", "E1"])
        bulk = list(schedule(args, self.points))
        self.assertEqual(len(bulk), 10)
        for entry in bulk:
            args.cell = entry[1]
            self.assertEqual(list(schedule(args, self.points)), [entry])
        args.cell = "test-B-1-none"
        with self.assertRaises(ValueError):
            list(schedule(args, self.points))
        args.cell = None
        with self.assertRaises(ValueError):
            list(schedule(args, [("test", "recorded", "B", self.root, "0"*64, None)]))

    def test_grading_cannot_relabel_an_arm_or_change_its_launch(self):
        from types import SimpleNamespace
        from q1.bundle_gateway import grade_capture
        args = SimpleNamespace(out=self.root, native_tools=True)
        task = SimpleNamespace(name="test")
        plan = self.root / "logical-plans.json"
        capture = self.root / "capture.json"
        plan.write_text('{"test":{}}')
        capture.write_text('{}')
        with self.assertRaisesRegex(ValueError, "execution mode"):
            grade_capture(args, task)
        plan.write_text('{"test":{"execution":"native-tools"}}')
        args.native_tools = False
        with self.assertRaisesRegex(ValueError, "execution mode"):
            grade_capture(args, task)
        args.native_tools = True
        capture.write_text('{"execution":"native-tools","launch_sha256":"changed"}')
        (self.root / "native-launch.json").write_text("{}")
        with self.assertRaisesRegex(ValueError, "launch evidence"):
            grade_capture(args, task)

    def test_isolated_grade_requires_explicit_native_capture(self):
        from types import SimpleNamespace
        from q1.bundle_gateway import grade_capture
        args = SimpleNamespace(out=self.root, native_tools=True, native_isolation=True)
        (self.root / "logical-plans.json").write_text('{"t":{"execution":"native-tools"}}')
        for record in ({}, {"execution": "other"}, {"execution": "native-tools"}):
            (self.root / "capture.json").write_text(json.dumps(record))
            with self.assertRaisesRegex(ValueError, "execution|launch evidence"):
                grade_capture(args, SimpleNamespace(name="t"))

    def test_native_e2_cannot_bypass_validation_with_explicit_points(self):
        args = campaign.parse_args([*self.args, "--native-tools", "--experiment", "E2"])
        with self.assertRaisesRegex(ValueError, "frozen"):
            list(schedule(args, self.points))

    def test_frozen_identity_controls_retry_after_cli_changes(self):
        args = campaign.parse_args([*self.args, "--native-tools", "--experiment", "E1"])
        identity = dict(execution="native-tools", kernel_commit="1"*40,
                        stock_elf_sha256="2"*64, probe_elf_sha256="3"*64)
        expected = list(schedule(args, self.points, identity=identity))
        args.native_tools = False
        self.assertEqual(list(schedule(args, self.points, identity=identity)), expected)
        self.assertTrue(all("--native-tools" in cmd for _, _, arms in expected for _, cmd in arms))
        self.assertEqual(freeze.cell_identity(identity, "E1", "test")["execution"], "native-tools")
        with self.assertRaises(ValueError):
            freeze.verify(dict(identity, execution="fallback"))

    def test_external_grader_binds_captured_mode_launch_and_elf(self):
        from q1.native_launch import read_capture
        launch = self.root / "native-launch.json"
        launch.write_text(json.dumps(dict(native=True, elf_sha256="stock")))
        (self.root / "logical-plans.json").write_text('{"task":{"execution":"native-tools","sha256":"s"}}')
        capture = self.root / "capture.json"
        record = dict(execution="native-tools", script_sha256="s", launch_sha256=freeze.digest(launch),
                      elf_sha256="stock")
        capture.write_text(json.dumps(record))
        read_capture(self.root, native=True, elf="stock")
        with self.assertRaises(ValueError):
            read_capture(self.root, native=True, elf="probe")
        for k in record:
            capture.write_text(json.dumps({key: v for key, v in record.items() if key != k}))
            with self.assertRaises(ValueError):
                read_capture(self.root, native=True, elf="stock")
        capture.write_text(json.dumps(record))
        launch.write_text("{}")
        with self.assertRaises(ValueError):
            read_capture(self.root, native=True, elf="stock")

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
