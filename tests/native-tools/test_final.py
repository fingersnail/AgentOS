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
from evidence import CheckerRejected, digest, failure_route, read, review, validate_plan
from full_matrix import batches, checklist, summarize, reopen
from receipts import CommandUnavailable, dispatch, pages, session_page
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
            events[3].update(truncated=True)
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
        later = dict(rows[1], request=4)
        put([later, *rows])
        self.assertEqual(self.verify()[0]["unverified_dispatch_lanes"], 1)
        changed = later["result"] + " "
        for item in (later, dict(later, request=True), dict(later, request=-1),
                     dict(later, request=5, result=changed, result_bytes=len(changed),
                          result_sha256=sha256(changed.encode()).hexdigest())):
            put([later, *rows, item])
            with self.assertRaises(ValueError):
                self.verify()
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

    def test_child_error_and_fallback_are_distinct(self):
        p = dict(guest=[[["native_run", ["false || true"]]]])
        parent = dict(kind="enter", id=1, parent=None, tool="bash", route="core",
                      attempt=1, interface="bytes", implemented=True)
        child = dict(parent, id=2, parent=1, tool="false")
        failure = dict(kind="return", id=2, status=1)
        events = [parent, child, failure, dict(child, id=3, tool="true"),
                  dict(kind="return", id=3, status=0), dict(kind="return", id=1, status=0)]
        job = dict(activity="job", coordinate=[0, 0], command_sha256=sha256(b"false || true").hexdigest(),
                   events=events)

        def verify(job):
            audit = dict(native_dispatch=dict(complete=True, jobs=[job]))
            return dispatch(dict(mechanisms=dict(tool_audit=audit)), p, {(0, 0): "job"})

        self.assertEqual(verify(job)["events"], 3)
        for change in (dict(fallback=True), dict(host_fallback=True), dict(interface="v1"),
                       dict(route="host"), dict(attempt=2), dict(implemented=False)):
            with self.subTest(change=change), self.assertRaises(ValueError):
                verify(dict(job, events=[parent, child, dict(failure, **change), *events[3:]]))
        with self.assertRaises(ValueError):
            verify(dict(job, retries=1))

    def test_failure_report_separates_polling_from_fallback(self):
        path = self.root/"capture.json"
        record = read(path)
        audit = record["rows"][0]["mechanisms"]["tool_audit"]
        audit["inputs"][0].append(dict(kind="tool-call", tool="shell_output"))
        store(path, record)
        # An incomplete poll proves neither a native success nor a Linux launch.
        self.assertEqual(failure_route(self.root), "unidentified")
        audit["native_dispatch"] = dict(jobs=[dict(events=[dict(kind="return", host_fallback=True)])])
        store(path, record)
        self.assertEqual(failure_route(self.root), "fallback")

    def test_success_cannot_hide_a_retried_operation(self):
        for stage in ("capture.json", "trial.json"):
            data = read(self.root/stage)
            data["rows"][0]["mechanisms"]["tool_audit"]["inputs"][0][3]["attempt"] = 2
            store(self.root/stage, data)
        with self.assertRaises(ValueError):
            self.verify()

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


class Tickets(unittest.TestCase):
    """The same worker may return a nonzero exit, or fork independent stacks."""

    def setUp(self):
        self.command = "false"
        self.activity = "native-job_" + "a"*32
        self.plan = dict(guest=[[["native_run", [self.command]]]], rounds=[{}],
                         shell_exit_codes={"0/0": 1})
        self.end = dict(kind="tool", tool="native_run", success=True, state="completed",
                        exit_code=1, error_class="process_exit", truncated=False)
        self.reply = dict(activity=self.activity, output="native-output_" + "a"*32,
                          state="completed", exit_code=1, text="", stream="stdout+stderr",
                          offset=0, next_offset=0, total_bytes=0, version=1, truncated=False)
        self.parent = dict(coordinate=[0, 0], activity=self.activity,
                           command_sha256=sha256(self.command.encode()).hexdigest(),
                           events=self.events("bash", "false", 1))
        self.log = dict(serial_complete=True, inputs=[[dict(kind="tool-call", tool="native_run"), self.end]],
                        native_dispatch=dict(complete=True, jobs=[self.parent]))
        self.row = dict(id=0, message="message_unit", mechanisms=dict(tool_audit=self.log))

    @staticmethod
    def events(root, tool, status):
        start = dict(kind="enter", id=0, parent=None, tool=root, attempt=1, implemented=True,
                     route="workspace" if root == "child" else "core", interface="workspace")
        return [start, dict(start, id=1, parent=0, tool=tool, route="core"),
                dict(kind="return", id=1, status=status), dict(kind="return", id=0, status=status)]

    def read_pages(self):
        def records(path):
            if path.name == "delay.jsonl":
                yield dict(message=self.row["message"], start_ns=0, logical_round=0)
            else:
                body = json.dumps(self.reply)
                yield dict(call="file_unit_0_0", request=1, result=body, result_bytes=len(body),
                           result_sha256=sha256(body.encode()).hexdigest())
        return pages(Path("."), [self.row], self.plan, True, records)

    def test_registered_exit_requires_serial_page_and_root(self):
        self.assertEqual(self.read_pages()[0][0, 0, 0][0], 1)
        self.plan["shell_previews"] = {"0/0": {"exit_code": 1}}
        del self.plan["shell_exit_codes"]
        self.assertEqual(self.read_pages()[3], [dict(state="observed", events=2)])
        self.plan["shell_exit_codes"] = {"0/0": 0}
        with self.assertRaises(ValueError):
            self.read_pages()
        self.plan.pop("shell_exit_codes")
        self.plan.pop("shell_previews")
        with self.assertRaises(ValueError):
            self.read_pages()

    def test_process_exit_cannot_mask_failure_or_tampering(self):
        for target, changes in [
                (self.end, dict(success=False)), (self.end, dict(error_class="job_failed")),
                (self.end, dict(state="running")), (self.end, dict(state="timed_out")),
                (self.end, dict(exit_code=True)), (self.reply, dict(exit_code=True)),
                (self.reply, dict(exit_code=0)), (self.reply, dict(state="failed")),
                (self.reply, dict(state="timed_out")), (self.reply, dict(total_bytes=1, truncated=True)),
                (self.parent["events"][-1], dict(status=0)), (self.parent["events"][-1], dict(status=127))]:
            with self.subTest(changes=changes), patch.dict(target, changes), self.assertRaises(ValueError):
                self.read_pages()
        for code in (0, 126, 127):
            with self.subTest(code=code), patch.dict(self.plan["shell_exit_codes"], {"0/0": code}), \
                    patch.dict(self.end, exit_code=code), patch.dict(self.reply, exit_code=code), \
                    patch.dict(self.parent["events"][-1], status=code), \
                    self.assertRaises(CommandUnavailable if code else ValueError):
                self.read_pages()

    def parallel(self):
        self.command = 'true & false & wait "$!"'
        self.plan["guest"][0][0][1][0] = self.command
        self.parent.update(command_sha256=sha256(self.command.encode()).hexdigest(),
                           events=self.events("bash", "wait", 1))
        self.log["native_dispatch"]["complete"] = False
        group = dict(coordinate=[0, 0], activity=self.activity, complete=True, pids=[2, 3],
                     children=[dict(pid=3, complete=True, events=self.events("child", "false", 1)),
                               dict(pid=2, complete=True, events=self.events("child", "true", 0))])
        self.log["native_children"] = [group]
        return group

    def test_wait_counts_each_stack_once(self):
        group = self.parallel()
        self.assertEqual(self.read_pages()[3], [dict(state="observed", events=6)])
        # Different jobs can allocate the same PID and call IDs. Do not share a stack.
        second = "native-job_" + "b"*32
        self.plan["guest"] *= 2
        self.plan["shell_exit_codes"]["1/0"] = 1
        self.log["native_dispatch"]["jobs"].append(dict(self.parent, activity=second, coordinate=[1, 0]))
        self.log["native_children"].insert(0, dict(group, activity=second, coordinate=[1, 0]))
        tickets = {(0, 0): self.activity, (1, 0): second}
        self.assertEqual(dispatch(self.row, self.plan, tickets)["events"], 12)
        self.log["native_children"].pop()
        with self.assertRaisesRegex(ValueError, "missing child group"):
            dispatch(self.row, self.plan, tickets)

    def test_raw_tickets_retain_causes_before_projection(self):
        from receipts import raw_workers
        group = self.parallel()
        parent = dict(self.parent, kind="native-dispatch", complete=True, child_pids=group["pids"])
        left, right = [dict(kind="native-dispatch", activity=self.activity, child_pid=c["pid"],
                            complete=True, events=c["events"]) for c in group["children"]]
        result = raw_workers([left, parent, right])
        self.assertEqual(result, raw_workers([parent, right, left]))
        self.assertEqual(result[self.activity]["events"], 6)
        for extra, reason in [([], "missing child"), ([left, left], "duplicate child"),
                              ([left, parent], "duplicate parent"), ([dict(left, child_pid=9)], "unbound child"),
                              ([dict(left, activity="foreign")], "unbound child ticket"),
                              ([dict(left, detached=True)], "detached"), ([dict(left, complete=False)], "unfinished")]:
            with self.subTest(reason=reason), self.assertRaisesRegex(ValueError, reason):
                raw_workers([right, parent, *extra])

    def test_wait_requires_exact_parent_and_children(self):
        group = self.parallel()
        child, other = group["children"]
        for target, changes, reason in [
                (child, dict(detached=True, complete=False), "detached"),
                (child, dict(detached=True), "detached"), (child, dict(complete=False), "unfinished"),
                (group, dict(complete=False), "incomplete child"), (group, dict(children=[other]), "missing child"),
                (group, dict(coordinate=[1, 0]), "parent"), (group, dict(activity="foreign"), "parent"),
                (group, dict(pids=[2, 2]), "duplicate"), (child, dict(pid=4), "unbound child"),
                (child, dict(activity="foreign"), "unbound child"),
                (group, dict(children=[child, child]), "duplicate child"),
                (self.log, dict(native_children=[group, group]), "duplicate"),
                (self.log["native_dispatch"], dict(jobs=[self.parent, self.parent]), "duplicate"),
                (self.log, dict(native_children=[]), "incomplete dispatch")]:
            with self.subTest(reason=reason), patch.dict(target, changes), self.assertRaisesRegex(ValueError, reason):
                dispatch(self.row, self.plan, {(0, 0): self.activity})

    def test_interrupt_does_not_close_a_missing_child(self):
        group = self.parallel()
        self.plan.update(recorded_sessions={"0/0": dict(session=5, action="open", expected="running"),
                                            "1/0": dict(session=5, action="interrupt", expected="130")})
        self.plan.pop("shell_exit_codes")
        self.plan["guest"][0][0][1].extend(["/", "open:5"])
        self.plan["guest"].append([["native_run", ["\x03", "/", "interrupt:5"]]])
        self.parent["events"][-1]["status"] = 130
        start = dict(self.parent["events"][0], tool="terminal.interrupt", route="workspace")
        control = dict(activity=self.activity, coordinate=[1, 0], control_number=1, control_pending=True,
                       command_sha256=sha256(b"\x03").hexdigest(), process_state="cancelled", process_exit=130,
                       events=[start, dict(kind="return", id=0, status=0)])
        self.log["native_dispatch"]["jobs"].append(control)
        def verify():
            return dispatch(self.row, self.plan, {(0, 0): self.activity, (1, 0): self.activity})
        with patch.dict(group, children=[]), self.assertRaisesRegex(ValueError, "missing child"):
            verify()
        with patch.dict(group["children"][0], detached=True), self.assertRaisesRegex(ValueError, "detached"):
            verify()
        self.assertEqual(verify()["events"], 7)
        for target, changes in [(control, dict(control_number=2)), (control, dict(process_exit=0)),
                                (control, dict(process_state="completed")),
                                (control["events"][-1], dict(status=130)), (start, dict(tool="terminal.poll")),
                                (group, dict(coordinate=[1, 0]))]:
            with self.subTest(changes=changes), patch.dict(target, changes), self.assertRaises(ValueError):
                verify()

    def test_parallel_cannot_hide_unsupported_child_or_incomplete_parent(self):
        group = self.parallel()
        child = group["children"][0]
        events = child["events"]
        for target, changes in [
                (group, dict(retry=True)), (child, dict(simulated=True)), (child, dict(pid=True)),
                (child, dict(events=events[:-1])), (child, dict(events=[events[0], events[-1]])),
                (events[0], dict(tool="bash")), (events[1], dict(parent=2)), (events[1], dict(interface="v1")),
                (events[2], dict(status=127)), (events[2], dict(host_fallback=True)),
                (events[3], dict(status=126)), (events[3], dict(id=False)),
                (self.parent["events"][1], dict(tool="printf")), (self.parent, dict(complete=False)),
                (self.parent, dict(child_pids=[2])), (self.parent["events"][0], dict(tool="child")),
                (self.parent, dict(events=self.parent["events"][:-1])), (self.parent, dict(control_number=1)),
                (self.parent, dict(command_sha256="wrong")), (self.log, dict(serial_complete=False))]:
            with self.subTest(changes=changes), patch.dict(target, changes), self.assertRaises(ValueError):
                dispatch(self.row, self.plan, {(0, 0): self.activity})
        with TemporaryDirectory() as root:
            events[-1]["host_fallback"] = True
            store(Path(root)/"capture.json", dict(rows=[self.row]))
            self.assertEqual(failure_route(Path(root)), "fallback")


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

    def test_reopen_reads_each_report_once_and_binds_its_directory(self):
        from joint.cpu_groups import E1_CPU_GROUPS, TERMINAL_GROUPS
        items = [dict(line=n, turns=[], bundle_sha256="b", script_sha256="s") for n in range(2, 58)]
        pins = dict(original="old", native="new", memory_mib=4096)
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            for line, repeat, widths in batches(items):
                directory = root/f"line-{line:03d}-r{repeat}"
                directory.mkdir()
                failed = []
                for width in widths:
                    group = E1_CPU_GROUPS[width][-1]
                    for delay in ("none", "uniform"):
                        name = f"w{width}-{delay}"
                        failed.append(name)
                        (directory/name).mkdir()
                        store(directory/name/"settings.json",
                              dict(pins, width=width, delay=delay, seed=17, repeat=repeat, group=group,
                                   order=["original", "native"], cpus=TERMINAL_GROUPS[group],
                                   bundle_sha256="b", script_sha256="s"))
                store(directory/"report.json", dict(line=line, repeat=repeat, requested=len(failed),
                                                    completed=[], failures=failed))
            opened = []
            read_bytes = Path.read_bytes
            def count(path):
                if path.name == "report.json":
                    opened.append(path)
                return read_bytes(path)
            with patch.object(Path, "read_bytes", count):
                result = reopen(root, items, pins)
            self.assertEqual((result["matched"], result["requested"]), (0, 560))
            self.assertEqual((len(opened), len(set(opened))), (168, 168))
            first = root/"line-002-r1"/"report.json"
            store(first, dict(read(first), line=3))
            with self.assertRaisesRegex(ValueError, "line mismatch"):
                reopen(root, items, pins)

    def test_repeat_cannot_mask_an_earlier_failure(self):
        with TemporaryDirectory() as name:
            root = Path(name)
            store(root/"report.json", dict(line=2, repeat=2))
            with self.assertRaisesRegex(ValueError, "repeat|repetition"):
                matrix([dict(line=2)], [root], [1], ["none"], repeat=1)


if __name__ == "__main__":
    unittest.main()
