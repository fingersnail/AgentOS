"""Fail-closed tests on generated plans, arguments and receipts only."""
from copy import deepcopy
from hashlib import sha256
import json
import os
import sys
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace
import unittest
from unittest.mock import patch

from coverage_report import matrix
from evidence import CheckerRejected, digest, read, review, validate_plan
from full_matrix import batches, checklist, summarize
from receipts import dispatch, session_page
from registration import check_command, command_index, formal, triggers
from test_harness import fixture, plan, script, store


class Stages(unittest.TestCase):
    def setUp(self):
        self.temp = TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)/"native"
        self.cfg = dict(width=1, cpus=[16, 17], group="16-17", memory_mib=512, native="new", original="old",
                        bundle_sha256="bundle", script_sha256="sequence", delay="none", seed=17)
        fixture(self.root, True, self.cfg)

    def verify(self):
        return review(self.root, True, self.cfg)

    def test_missing_stage_and_default_route(self):
        for file in ("trial.json", "capture.json", "native-launch.json", "process/usage.json",
                     "answers/0000-participant/check.json", "logical-plans.json", "delay.jsonl", "tool-results.jsonl"):
            path = self.root/file
            before = path.read_bytes()
            path.unlink()
            with self.assertRaises(FileNotFoundError):
                self.verify()
            path.write_bytes(before)
        for name, changes in [
                ("capture", dict(actual_http=3)), ("capture", dict(toolbox_sha256={"guest": "volume"})),
                ("trial", dict(replay_status="incomplete")), ("trial", dict(retries=1)),
                ("trial", dict(execution="linux")), ("native-launch", dict(host_compute=True)),
                ("native-launch", dict(tool_volume="tool-disk")), ("trial", dict(tool_effects=["ok"])),
                ("trial", dict(launch_sha256="unrelated"))]:
            path = self.root/(name+".json")
            original = read(path)
            store(path, dict(original, **changes))
            with self.subTest(name=name, changes=changes), self.assertRaises(ValueError):
                self.verify()
            store(path, original)

    def rebind(self, file, key):
        for stage in ("capture.json", "trial.json"):
            path = self.root/stage
            store(path, dict(read(path), **{key: digest(file)}))

    def test_rehashed_injection(self):
        launch = self.root/"native-launch.json"
        original = read(launch)
        for extra in (["-drive", "file=guest-tools,id=tools"], ["-serial", "tcp:host"],
                      ["-object", "filter-redirector,id=host"], ["-fw_cfg", "name=opt/agent-os/file/tool,file=x"]):
            store(launch, dict(original, argv=original["argv"]+extra))
            self.rebind(launch, "launch_sha256")
            with self.assertRaises(ValueError):
                self.verify()

    def test_rehashed_output_and_checker(self):
        outputs = self.root/"gateway-outputs.json"
        events = read(outputs)
        store(outputs, [dict(events[0], file=dict(events[0]["file"], base64="bm8="))])
        self.rebind(outputs, "outputs_sha256")
        with self.assertRaisesRegex(ValueError, "submitted bytes"):
            self.verify()
        store(outputs, events)
        self.rebind(outputs, "outputs_sha256")
        grade = self.root/"answers/0000-participant/check.json"
        store(grade, dict(read(grade), first={"passed": False}, recheck={"passed": True}))
        with self.assertRaisesRegex(ValueError, "verdict changed"):
            self.verify()
        trial = read(self.root/"trial.json")
        trial["rows"][0]["passed"] = False
        store(self.root/"trial.json", trial)
        with self.assertRaises(CheckerRejected):
            self.verify()

    def test_completion_must_match_actual_result(self):
        for stage in ("capture.json", "trial.json"):
            data = read(self.root/stage)
            events = data["rows"][0]["mechanisms"]["tool_audit"]["inputs"][0]
            events[3].update(exit_code=2)
            store(self.root/stage, data)
        with self.assertRaisesRegex(ValueError, "serial and gateway"):
            self.verify()

    def test_completion_must_precede_next_call(self):
        for stage in ("capture.json", "trial.json"):
            data = read(self.root/stage)
            events = data["rows"][0]["mechanisms"]["tool_audit"]["inputs"][0]
            events[3], events[4] = events[4], events[3]
            store(self.root/stage, data)
        with self.assertRaisesRegex(ValueError, "serial order"):
            self.verify()

    def test_swapped_or_missing_reply(self):
        path = self.root/"tool-results.jsonl"
        rows = [json.loads(line) for line in path.read_bytes().splitlines()]
        def put(items):
            path.write_text("".join(json.dumps(r)+"\n" for r in items))
        put([*rows, dict(rows[1], request=4)])
        self.assertEqual(self.verify()[0]["unverified_dispatch_lanes"], 1)
        for variant in (rows[1:], rows[:-1], [*rows, rows[0]], [*rows, dict(rows[1], call="other")]):
            put(variant)
            with self.assertRaises(ValueError):
                self.verify()
        for changes in (dict(activity="activity_"+"1"*32), dict(exit_code=127), dict(truncated=True),
                        dict(offset=3), dict(output="host"), dict(state="failed")):
            bad = deepcopy(rows)
            updated = json.dumps(dict(json.loads(rows[1]["result"]), **changes))
            bad[1].update(result=updated, result_bytes=len(updated), result_sha256=sha256(updated.encode()).hexdigest())
            put(bad)
            with self.subTest(changes=changes), self.assertRaises(ValueError):
                self.verify()

    def test_retry_after_failed_dispatch(self):
        for file in ("capture.json", "trial.json"):
            data = read(self.root/file)
            events = data["rows"][0]["mechanisms"]["tool_audit"]["inputs"][0]
            events[:0] = [events[2], dict(events[3], success=False)]
            store(self.root/file, data)
        with self.assertRaises(ValueError):
            self.verify()

    def test_nested_dispatch(self):
        p = plan(True)
        p["guest"] = [[["native_run", ["x", "/", "once", 10, 10]]]]
        outer = dict(kind="enter", id=1, parent=None, route="core", tool="bash", attempt=1,
                     implemented=True, interface="bytes")
        inner = dict(outer, id=2, parent=1, route="language", tool="python")
        trace = dict(activity="a", coordinate=[0, 0], command_sha256=sha256(b"x").hexdigest(),
                     events=[outer, inner, dict(kind="return", id=2, status=0), dict(kind="return", id=1, status=0)])
        def evaluate(t):
            log = dict(native_dispatch=dict(complete=True, jobs=[t]))
            return dispatch(dict(mechanisms=dict(tool_audit=log)), p, {(0, 0): "a"})
        self.assertEqual(evaluate(trace)["events"], 2)
        for change in (dict(parent=7), dict(route="host"), dict(tool="linux.run"), dict(attempt=2),
                       dict(route="trace-effect"), dict(implemented=False), dict(id=1), dict(interface="v1"),
                       dict(host_compute=True), dict(fallback=True)):
            bad = deepcopy(trace)
            bad["events"][1].update(change)
            with self.assertRaises(ValueError):
                evaluate(bad)
        with self.assertRaises(ValueError):
            evaluate(dict(trace, events=trace["events"][:-1]))

    def test_interrupt_and_session_offsets(self):
        previous = {}
        step = dict(action="open", session=7, expected="running")
        first = dict(activity="a", offset=0, next_offset=2, state="running", exit_code=None, version=1)
        session_page(step, first, b"ok", previous, True)
        interrupt = dict(step, action="interrupt", expected=130)
        final = dict(first, offset=2, state="cancelled", exit_code=130, version=2)
        for change in (dict(activity="b"), dict(offset=0), dict(state="completed")):
            with self.assertRaises(ValueError):
                session_page(interrupt, dict(final, **change), b"", previous.copy(), True)
        session_page(interrupt, final, b"", previous, True)

    def test_pinned_plan(self):
        path = self.root/"logical-plans.json"
        p = read(path)
        p["participant"]["guest"][0][1][1][0] = "printf fabricated"
        store(path, p)
        with self.assertRaises(ValueError):
            self.verify()


class Index(unittest.TestCase):
    def test_current_gateway_cli_stops_before_input(self):
        from paired import invoke
        from q1 import bundle_gateway

        class AtValidation(Exception):
            pass

        with TemporaryDirectory() as d, patch.dict(os.environ, TMPDIR=d, AGENT_OS_TOOL_VOLUME=""):
            root = Path(d)
            args = SimpleNamespace(native="new", original="old", checker_volume="checker", cache="cache",
                                   registration=root)
            settings = dict(cpus=[16, 17], width=1, delay="none", memory_mib=4096, script_sha256="s",
                            bundle_sha256="b", plans={"native": "new-plan", "original": "old-plan"})
            for arm in ("native", "original"):
                for phase in ("collect", "grade"):
                    with patch("paired.subprocess.run", return_value=SimpleNamespace(returncode=0)) as run:
                        invoke(args, settings, phase, arm, root/arm, root)
                    run.assert_called_once()
                    argv, = run.call_args.args
                    self.assertEqual(run.call_args.kwargs["env"]["NT_PLAN_SHA256"], settings["plans"][arm])
                    self.assertEqual("--native-tools" in argv, arm == "native")
                    self.assertEqual("--native-isolation" in argv, arm == "native" and phase == "collect")
                    with patch.object(sys, "argv", argv[2:]), patch.object(bundle_gateway, "validate",
                            side_effect=AtValidation) as validate, self.assertRaises(AtValidation):
                        bundle_gateway.main()
                    validate.assert_called_once_with(root, "b")

    def test_schedule_scope_and_arms(self):
        trace = ["tests/bench.py", "q1", "trace", "--side", "guest"]
        result = check_command(dict(role="trace-effect"), "guest", trace, {})
        self.assertTrue(result["effect"])
        self.assertFalse(result["native_requested"])
        with self.assertRaises(ValueError):
            check_command(dict(role="mechanism"), "guest", trace, {})
        entry = dict(role="model-io", lines=[7])
        cmd = ["driver", "--", "-m", "q1.bundle_gateway", "--bundle", "A", "--sha256", "sha",
               "--delay", "none", "--width", "128", "--separate-shell-deadlines", "--model-io", "1",
               "--native-tools", "--native-isolation"]
        inputs = {7: ("sha", "A", "A")}
        self.assertTrue(check_command(entry, "on", cmd, inputs)["native_requested"])
        for bad in (cmd[:-1], cmd[:-2], cmd+["--boot-toolbox-receipt", "x"],
                    ["--native-tools", *cmd[:-2], "--native-isolation"], cmd+["--native-tools"]):
            with self.assertRaises(ValueError):
                check_command(entry, "on", bad, inputs)
        with self.assertRaises(ValueError):
            check_command(entry, "off", cmd, inputs)

    def test_no_execution_credit_for_trace_or_nested_names(self):
        items = [{"line": i} for i in range(56)]
        self.assertEqual(sum(2*len(widths) for _, _, widths in batches(items)), 560)
        self.assertEqual(sum(len(x) for x in checklist()["protocol"].values()), 152)
        marks = dict(turns=script()["rounds"], line=2, mode="A")
        for turn in marks["turns"]:
            for op in turn["operations"]:
                op.update(route="shell", dependencies=[])
        marks["turns"][0]["operations"][1]["dependencies"].append(
            dict(tool="python3", via=["pipeline"], status="pending", family=["-c"]))
        triggers(plan(True), marks)
        self.assertEqual(marks["turns"][0]["guest_calls"][1]["operation"], 1)
        edge, = command_index([marks])
        self.assertEqual((edge["call"], edge["role"], edge["execution"]), (1, "nested", "unverified"))
        with self.assertRaises(ValueError):
            formal([], {})
        trial = [dict(points=n, matched=n, unverified_dispatch_lanes=1) for n in [336, 112, 112]]
        self.assertEqual(summarize(trial)["tools"], "unverified")
        with self.assertRaises(ValueError):
            summarize(trial[:2])

    def test_wrong_stream_destination(self):
        step = dict(kind="compute", logical_sha256="0", program="abc", name="a", capacity=64, output="/app/out")
        pack = dict(native_steps={"0": step}, provider_source="recorded")
        p = plan(True)
        p["guest"][1][0][1][2] = "once"
        p["guest"][0][1] = ["work.run_file", ["a", "abc", "/app/out", 64]]
        validate_plan(p, script(), pack, "/app")
        p["guest"][0][1][1][2] = "/app/other"
        with self.assertRaisesRegex(ValueError, "stream destination"):
            validate_plan(p, script(), pack, "/app")

    def test_denial_cannot_be_replayed_as_a_command(self):
        s = script()
        s["rounds"][0]["operations"][1]["call_id"] = "a"
        s["rounds"][1]["tool_results"] = [dict(call_id="a", output="exec_command failed: CreateProcess Rejected(x)")]
        with self.assertRaisesRegex(ValueError, "denial"):
            validate_plan(plan(True), s, dict(provider_source="reference_solution"), "/app")

    def test_repeat_cannot_mask_an_earlier_failure(self):
        with TemporaryDirectory() as name:
            root = Path(name)
            store(root/"report.json", dict(line=2, repeat=2))
            with self.assertRaisesRegex(ValueError, "repeat|repetition"):
                matrix([dict(line=2)], [root], [1], ["none"], repeat=1)


if __name__ == "__main__":
    unittest.main()
