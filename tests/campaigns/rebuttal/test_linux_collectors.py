import hashlib
import json
import os
from contextlib import ExitStack
from pathlib import Path
import resource
import runpy
import subprocess
import sys
import tarfile
import tempfile
from textwrap import dedent
import unittest
import zipfile
from unittest.mock import patch

from linux_guest import remaining_processes, workload
from progress import monitored, preserve_checker_verdicts, progress


class LinuxCollectorTest(unittest.TestCase):
    def test_launcher_has_guest_execute_permission_after_private_build(self):
        from linux_vm import append_launcher

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            binary = root / "trace-entry"
            binary.write_bytes(b"#!/bin/sh\nexit 0\n")
            binary.chmod(0o700)
            image = root / "adapter.tar"
            with tarfile.open(image, "w"):
                pass
            append_launcher(image, binary)
            with tarfile.open(image) as archive:
                entry = archive.getmember("src/tests/baselines/trace-entry")
                self.assertEqual(entry.mode, 0o755)
                self.assertEqual(archive.extractfile(entry).read(), binary.read_bytes())
            self.assertEqual(binary.stat().st_mode & 0o777, 0o700)

    def test_guest_collectors_readable_after_private_checkout(self):
        from linux_vm import append_collectors

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            script = root / "tests/collector.py"
            script.parent.mkdir()
            script.write_bytes(b"print('ready')\n")
            script.chmod(0o600)
            image = root / "adapter.tar"
            with tarfile.open(image, "w"):
                pass
            append_collectors(image, root, ["tests/collector.py"])
            with tarfile.open(image) as archive:
                entry = archive.getmember("src/tests/collector.py")
                self.assertEqual(entry.mode, 0o644)
                self.assertEqual(archive.extractfile(entry).read(), script.read_bytes())
            self.assertEqual(script.stat().st_mode & 0o777, 0o600)

    def test_guest_dsh_modules_readable_after_private_install(self):
        from linux_vm import append_dsh_modules
        from campaigns.t0387.adapter import NODE, ENTRY

        with tempfile.TemporaryDirectory() as tmp:
            modules = Path(tmp) / "node_modules"
            modules.mkdir(mode=0o700)
            for name, mode in ((NODE, 0o700), (ENTRY, 0o600)):
                path = modules / name
                path.parent.mkdir(parents=True)
                path.parent.chmod(0o700)
                path.write_bytes(name.encode())
                path.chmod(mode)
            image = Path(tmp) / "adapter.tar"
            with tarfile.open(image, "w"):
                pass
            append_dsh_modules(image, modules)
            prefix = "src/tests/campaigns/t0387/toolchain/node_modules"
            with tarfile.open(image) as archive:
                for member in archive:
                    if member.isdir():
                        self.assertEqual(member.mode & 0o005, 0o005, member.name)
                for name, mode in ((NODE, 0o755), (ENTRY, 0o644)):
                    member = archive.getmember(f"{prefix}/{name}")
                    self.assertEqual(member.mode, mode)
                    self.assertEqual(archive.extractfile(member).read(), name.encode())
            self.assertEqual(modules.stat().st_mode & 0o777, 0o700)
            self.assertEqual((modules / NODE).stat().st_mode & 0o777, 0o700)
            self.assertEqual((modules / ENTRY).stat().st_mode & 0o777, 0o600)

    def test_private_task_roots_share_one_directory_scan(self):
        ext = Path(__file__).resolve().parents[3] / "tools/linux-ext"
        with tempfile.TemporaryDirectory() as tmp, ExitStack() as mocks:
            mocks.enter_context(patch.object(sys, "path", [str(ext), *sys.path]))
            import task_environment

            root = Path(tmp)
            port, routes = root / "port", root / "routes"
            port.write_text("4139")
            routes.write_text("Iface Destination\n")
            guest_paths = {"/run/m7-fixed-model-port": port, "/proc/net/route": routes}
            mocks.enter_context(patch.object(task_environment, "Path", lambda p: guest_paths.get(p, Path(p))))
            lower_dirs = [("/usr", ["lib"], []), ("/usr/lib", ["pkg"], []), ("/usr/lib/pkg", [], [])]
            walk = mocks.enter_context(patch.object(os, "walk", side_effect=lambda _: iter(lower_dirs)))
            policy = json.dumps({"nftables": [{"chain": {"policy": "drop"}}]}).encode()
            mocks.enter_context(patch.object(subprocess, "check_output", return_value=policy))
            mocks.enter_context(patch.object(subprocess, "run"))

            with task_environment.task_systems(root / "lanes", 3, os.getuid(), os.getgid(), 4139):
                packages = [root / "lanes" / str(i) / "upper/lib/pkg" for i in range(3)]
                self.assertEqual(len({p.stat().st_ino for p in packages}), 3)
                (packages[0] / "private").touch()
                self.assertFalse(any((p / "private").exists() for p in packages[1:]))
            walk.assert_called_once_with("/usr")

    def test_failed_wire_audits_preserve_other_configurations(self):
        ext = Path(__file__).resolve().parents[3] / "tools/linux-ext"
        with patch.object(sys, "path", [str(ext), *sys.path]):
            audit = runpy.run_path(str(ext / "terminal-series.py"))["audit_capture"]
            with tempfile.TemporaryDirectory() as tmp:
                round_dir = Path(tmp) / "round-1"
                raw = round_dir / "guest/raw"
                raw.mkdir(parents=True)
                (raw / "a-malformed.json").write_text("{")
                (raw / "b-timeout.json").write_text(json.dumps({"sessions": [{"model_calls": 1}]}))
                (raw / "c-complete.json").write_text(json.dumps({"sessions": [{"model_calls": 2}]}))
                with patch("q1.model_delay.timed_calls", side_effect=[ValueError("interpreter timeout"), [1, 2]]) as calls:
                    result = audit(round_dir, "none", 0, ["codex"])
        self.assertEqual([c.args[0].name for c in calls.call_args_list], ["b-timeout", "c-complete"])
        self.assertEqual(set(result["wire_errors"]), {"a-malformed", "b-timeout"})
        self.assertEqual(result["wire_error"], result["wire_errors"]["a-malformed"][0])
        self.assertEqual(result["wire_errors"]["b-timeout"], ["interpreter timeout"])
        self.assertEqual(result["calls"], 2)
        self.assertFalse(result["wire_verified"])

    def test_idle_watch_sees_original_verdicts_in_its_private_checker_export(self):
        with tempfile.TemporaryDirectory() as tmp:
            workspace = Path(tmp) / "score"
            data = workspace / "cell/pair/data"
            data.mkdir(parents=True)
            export = workspace / "checker-capture-one/data"
            gateway = export / "answers/0000-task/check.json"
            linux = export / "round-1/checks/16-codex-on-resident/0/check.json"
            telemetry = export / "process/usage.json"
            other = Path(tmp) / "other/checker-capture-two/data/answers/0000-task/check.json"
            for path in (telemetry, other, gateway, linux):
                path.parent.mkdir(parents=True, exist_ok=True)
            telemetry.write_text("{}")
            other.write_text('{"first": {"passed": true}}')
            self.assertEqual(progress(data, workspace), {})
            for verdict in (gateway, linux):
                verdict.write_text('{"first": {"passed": false}}')
            observed = progress(data, workspace)
            self.assertEqual(set(observed), {
                "checker-workspace/" + str(verdict.relative_to(workspace)) for verdict in (gateway, linux)
            })
            self.assertEqual(progress(data), {})
            telemetry.write_text('{"cpu": 1}')
            self.assertEqual(progress(data, workspace), observed)
            linux.write_text('{"first": {"passed": false}, "recheck": {"passed": false}}')
            self.assertNotEqual(progress(data, workspace), observed)

    def test_grade_timeout_preserves_exact_original_verdicts_after_export_cleanup(self):
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "pair"
            (out / "data").mkdir(parents=True)
            expected = {}
            with tempfile.TemporaryDirectory(dir=tmp) as scratch:
                export = Path(scratch) / "checker-capture-one/data"
                for relative, verdict in {
                    "answers/0000-task/check.json": b'{ "first": {"passed": true} }',
                    "round-1/checks/cli/1/check.json": b'{"first":{"passed":false},"recheck":{"passed":false}}',
                    "round-1/checks/cli/2/check.json": b'{"first":null}',
                    "round-1/checks/cli/3/check.json": b'{"first":',
                }.items():
                    path = export / relative
                    path.parent.mkdir(parents=True)
                    path.write_bytes(verdict)
                    if relative.startswith("answers/") or "/cli/1/" in relative:
                        expected[str(path.relative_to(scratch))] = verdict
                rc = monitored([sys.executable, "-c", "import time; time.sleep(30)"],
                               out, "grade", {"TMPDIR": scratch}, out, idle=10, limit=0.1)
            self.assertEqual(rc, 124)
            self.assertEqual(json.loads((out / "grade-stall.json").read_text())["cause"], "maximum elapsed")
            with zipfile.ZipFile(out / "grade-partial-checks.zip") as archive:
                self.assertEqual(set(archive.namelist()), {*expected, "manifest.json"})
                manifest = json.loads(archive.read("manifest.json"))
                self.assertEqual(manifest["checks"], {k: hashlib.sha256(v).hexdigest() for k, v in expected.items()})
                for name, raw in expected.items():
                    self.assertEqual(archive.read(name), raw)

    def test_partial_archive_excludes_verdicts_written_after_the_timeout_sample(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "data").mkdir()
            checks = root / "checker-capture-one/data/answers"
            before = checks / "0000-task/check.json"
            before.parent.mkdir(parents=True)
            before.write_text('{"first":{"passed":false}}')
            boundary = progress(root / "data", root)
            before.write_text('{"first":{"passed":false},"recheck":{"passed":true}}')
            after = checks / "0001-task/check.json"
            after.parent.mkdir()
            after.write_text('{"first":{"passed":true}}')
            archive = root / "partial.zip"
            preserve_checker_verdicts(root, boundary, archive)
            self.assertFalse(archive.exists())

    def test_vm_files_use_the_emulators_own_descriptor_budget(self):
        ext = Path(__file__).resolve().parents[3] / "tools/linux-ext"
        with patch.object(sys, "path", [str(ext), *sys.path]):
            import guest_account

        limits = resource.getrlimit(resource.RLIMIT_NOFILE)
        if limits[1] != resource.RLIM_INFINITY and limits[1] <= 64:
            self.skipTest("requires a hard descriptor limit above 64")
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)
            try:
                resource.setrlimit(resource.RLIMIT_NOFILE, (64, limits[1]))
                guest_account.run([sys.executable, "-c",
                                   "import json, resource; print(json.dumps(resource.getrlimit(resource.RLIMIT_NOFILE)))"],
                                  out, 10)
                self.assertEqual(json.loads((out / "console.log").read_bytes()), [limits[1], limits[1]])
                self.assertEqual(resource.getrlimit(resource.RLIMIT_NOFILE), (64, limits[1]))
            finally:
                resource.setrlimit(resource.RLIMIT_NOFILE, limits)

    def test_resident_terminal_observation_outlives_one_poll(self):
        ext = Path(__file__).resolve().parents[3] / "tools/linux-ext"
        with patch.object(sys, "path", [str(ext), *sys.path]):
            from replay import Replay

        properties = {"code": {}, "timeout": {"minimum": 0.01, "maximum": 300}, "replay": {}}
        tools = [{"name": "mcp__session__python", "input_schema": {"properties": properties}}]
        for expected, lifetime, timeout in (("running", 7200000, 35), (None, 7200000, 35),
                                            ("0", 7200000, 300), ("1", 62500, 62.5)):
            with self.subTest(expected=expected, lifetime=lifetime):
                plan = {"rounds": [[{"tool": "exec_command"}], [{"tool": "complete"}]],
                        "adapter_wait_ms": {"0": 35000}, "terminal_observations": [0],
                        "job_lifetime_ms": {"0": lifetime},
                        "recorded_sessions": {"0/0": dict(session=9, ordinal=0, expected=expected, wait_ms=30000)}}
                replay = Replay(["pass"], True, None, plan=plan, cli="claude")
                reply, _ = replay.response("messages", {"tools": tools})
                args = reply["content"][0]["input"]
                self.assertEqual(args["timeout"], timeout)
                self.assertEqual(args["replay"]["sessions"], [9])
                self.assertEqual(plan["recorded_sessions"]["0/0"]["wait_ms"], 30000)

    def test_resident_foreground_shell_respects_declared_cap_and_child_budget(self):
        ext = Path(__file__).resolve().parents[3] / "tools/linux-ext"
        with patch.object(sys, "path", [str(ext), *sys.path]):
            from replay import Replay

        tools = [{"name": "mcp__session__python", "parameters": {"properties": {"timeout": {"maximum": 90}}}}]
        for observed, budget, expected in ((True, {}, 90), (True, {"0": 40000}, 40), (False, {}, None)):
            plan = {"rounds": [[{"tool": "exec_command"}], [{"tool": "complete"}]],
                    "terminal_observations": [0] if observed else [], "terminal_job_lifetime_ms": budget}
            replay = Replay(["pass"], True, None, plan=plan, cli="codex")
            reply, _ = replay.response("responses", {"tools": tools})
            args = json.loads(reply["output"][0]["arguments"])
            self.assertEqual(args.get("timeout"), expected)

    def test_resident_timeout_survives_loss_of_numeric_schema_bounds(self):
        ext = Path(__file__).resolve().parents[3] / "tools/linux-ext"
        with patch.object(sys, "path", [str(ext), *sys.path]):
            from replay import invocation

        # The client can project MCP's number schema without minimum/maximum.
        for bounds, cap in (({"type": "number"}, 300), ({"maximum": 900}, 300), ({"maximum": 80}, 80)):
            tools = [{"name": "mcp__session__python", "parameters": {"properties": {"timeout": bounds}}}]
            with self.subTest(bounds=bounds):
                _, _, args = invocation(tools, "pass", True, terminal_job_lifetime_ms=7200000, wait_for_exit=True)
                self.assertEqual(args["timeout"], cap)
                _, _, poll = invocation(tools, "pass", True, adapter_wait_ms=35000)
                self.assertEqual(poll["timeout"], 35)
                with self.assertRaisesRegex(ValueError, "cannot represent"):
                    invocation(tools, "pass", True, adapter_wait_ms=301000)

    def test_resident_continuation_uses_one_execution_and_one_logical_turn(self):
        from q1.linux_wire import verify_controls
        ext = Path(__file__).resolve().parents[3] / "tools/linux-ext"
        with patch.object(sys, "path", [str(ext), *sys.path]):
            from replay import Replay

        with tempfile.TemporaryDirectory() as tmp, subprocess.Popen(
                [sys.executable, "-B", str(ext / "mcp.py"), "--cwd", tmp],
                stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True) as proc:
            def rpc(method, params):
                print(json.dumps(dict(jsonrpc="2.0", id=1, method=method, params=params)), file=proc.stdin, flush=True)
                return json.loads(proc.stdout.readline())

            try:
                schema = next(t for t in rpc("tools/list", {})["result"]["tools"] if t["name"] == "python")["inputSchema"]
                schema["properties"]["timeout"]["maximum"] = 0.1
                tools = [dict(name="mcp__session__python", parameters=schema)]
                plan = dict(rounds=[[{"tool": "exec_command"}], [{"tool": "complete"}]],
                            terminal_observations=[0], terminal_job_lifetime_ms={"0": 4000})
                code = "import time; open('calls','a').write('x'); time.sleep(0.25); print('finished')"
                for route, cli in (("responses", "codex"), ("messages", "claude")):
                    with self.subTest(cli=cli):
                        replay = Replay([code], True, None, plan=plan, cli=cli)
                        request = {"tools": tools}
                        activity = None
                        for index in range(40):
                            message, _ = replay.response(route, request)
                            if len(replay.sent) == 2:
                                break
                            args = (message["content"][0]["input"] if route == "messages"
                                    else json.loads(message["output"][0]["arguments"]))
                            if not index:
                                self.assertEqual((args["job_lifetime_ms"], args["timeout"]), (4000, 0.1))
                            else:
                                self.assertEqual(args, dict(code="", resume=activity))
                                self.assertEqual(replay.response_control["round"], 0)
                            result = rpc("tools/call", dict(name="python", arguments=args))["result"]
                            text = result["content"][0]["text"]
                            status = json.loads(text)
                            if not index:
                                activity = status["activity"]
                                self.assertEqual(status["reason"], "running")
                                bad = rpc("tools/call", dict(name="python", arguments=dict(code="pass", resume=activity)))
                                self.assertIn("error", bad)
                            if route == "messages":
                                block = dict(type="tool_result", tool_use_id=f"call_{index}", content=text)
                                request["messages"] = [{"role": "user", "content": [block]}]
                            else:
                                request["input"] = [dict(type="function_call_output", call_id=f"call_{index}", output=text)]
                        self.assertEqual(len(replay.sent), 2)
                        self.assertEqual(status["output"].strip(), "finished")
                        self.assertEqual(len(replay.tools), 1)
                        self.assertGreater(replay.polls, 0)
                        row = dict(shell_controls=replay.shell_controls, shell_terminals=replay.shell_terminals,
                                   pending_tool_polls=replay.polls)
                        verify_controls(row, plan)
                        replay.shell_controls[0]["arguments"]["resume"] = "other"
                        with self.assertRaises(ValueError):
                            verify_controls(row, plan)
                self.assertEqual((Path(tmp) / "calls").read_text(), "xx")
                args = dict(code="import time; time.sleep(3)", replay=dict(lane=0, round=0, sessions=[]),
                            timeout=0.05, job_lifetime_ms=150)
                for _ in range(10):
                    result = rpc("tools/call", dict(name="python", arguments=args))["result"]
                    status = json.loads(result["content"][0]["text"])
                    if status["reason"] != "running":
                        break
                    args = dict(code="", resume=status["activity"])
                self.assertTrue(result["isError"])
                self.assertEqual((status["reason"], status["exit_code"]), ("timeout", 124))
                self.assertIn("error", rpc("tools/call", dict(name="python", arguments=args)))
            finally:
                proc.stdin.close()
                proc.wait(timeout=5)

    def test_fixed_resident_round_requires_a_successful_interpreter_result(self):
        ext = Path(__file__).resolve().parents[3] / "tools/linux-ext"
        with patch.object(sys, "path", [str(ext), *sys.path]):
            from replay import Replay

            tools = [{"name": "mcp__session__python", "input_schema": {"properties": {"code": {}}}}]
            plan = {"rounds": [[{"tool": "exec_command"}], [{"tool": "complete"}]]}
            for route, cli in (("messages", "claude"), ("responses", "codex")):
                for code, reason, call, denied in ((0, "exit", "call_0", False), (1, "exit", "call_0", False),
                                                   (124, "timeout", "call_0", False), (0, "exit", "unrelated", False),
                                                   (None, None, "call_0", True)):
                    with self.subTest(cli=cli, code=code, call=call):
                        replay = Replay(["pass"], True, None, plan=plan, cli=cli)
                        replay.response(route, {"tools": tools})
                        content = "tool call refused" if denied else json.dumps(dict(output="result", exit_code=code, reason=reason))
                        if route == "messages":
                            block = dict(type="tool_result", tool_use_id=call, is_error=denied,
                                         content=[dict(type="text", text=content)])
                            request = {"messages": [{"role": "user", "content": [block]}]}
                        else:
                            output = [dict(type="input_text", text="Wall time: 0.1 seconds"),
                                      dict(type="input_text", text=content)]
                            request = {"input": [dict(type="function_call_output", call_id=call, output=output)]}
                        if code == 0 and call == "call_0":
                            replay.response(route, request)
                            self.assertEqual(len(replay.sent), 2)
                        else:
                            with self.assertRaises(ValueError) as caught:
                                replay.response(route, request)
                            receipt = caught.exception.receipt
                            self.assertEqual(receipt["call_id"], "call_0")
                            self.assertEqual(receipt["logical_round"], 0)
                            if call == "call_0":
                                self.assertIn("tool call refused" if denied else "result", receipt["result"])
                                self.assertEqual(receipt["exit_code"], code)
                            self.assertEqual(len(replay.sent), 1)

    def test_fixed_bash_round_needs_its_own_foreground_result(self):
        ext = Path(__file__).resolve().parents[3] / "tools/linux-ext"
        with patch.object(sys, "path", [str(ext), *sys.path]):
            from replay import Replay
            from shell_continuation import NativeShellError

            tools = [{"name": "Bash", "input_schema": {"properties": {"command": {"type": "string"}}}}]
            plan = {"rounds": [[{"tool": "exec_command"}], [{"tool": "complete"}]]}
            for result, error in (
                ({"content": [{"type": "text", "text": "written"}]}, None),
                ({}, None),  # A tool result can acknowledge a command with no output.
                ({"is_error": True, "content": "native tool refused the command"}, NativeShellError),
                ({"tool_use_id": "unrelated", "content": "written"}, ValueError),
                ({"content": "Command running in background with ID: job1. Output is being written to: /tmp/log"}, ValueError),
            ):
                with self.subTest(result=result):
                    replay = Replay(["pass"], False, None, plan=plan, cli="claude")
                    first, _ = replay.response("messages", {"tools": tools})
                    call = first["content"][0]
                    block = {"type": "tool_result", "tool_use_id": call["id"], **result}
                    request = {"tools": tools, "messages": [{"role": "user", "content": [block]}]}
                    if error:
                        with self.assertRaises(error) as caught:
                            replay.response("messages", request)
                        if error is NativeShellError:
                            self.assertEqual(caught.exception.receipt["result"], result["content"])
                        self.assertEqual(len(replay.sent), 1)
                        self.assertEqual(replay.polls, 0)
                    else:
                        reply, _ = replay.response("messages", request)
                        self.assertEqual(reply["content"][0]["text"], "complete")

    def test_registered_background_bash_round_keeps_its_poll_and_exit(self):
        ext = Path(__file__).resolve().parents[3] / "tools/linux-ext"
        with patch.object(sys, "path", [str(ext), *sys.path]):
            from replay import Replay

            tools = [{"name": "Bash"}, {"name": "TaskOutput"}]
            plan = {"rounds": [[{"tool": "exec_command"}], [{"tool": "complete"}]], "terminal_observations": [0]}
            replay = Replay(["pass"], False, None, plan=plan, cli="claude")
            reply, _ = replay.response("messages", {"tools": tools})
            for content in (
                "Command running in background with ID: job1. Output is being written to: /tmp/log",
                "<task_id>job1</task_id><status>completed</status><exit_code>0</exit_code><output>ok</output>",
            ):
                call = reply["content"][0]
                block = {"type": "tool_result", "tool_use_id": call["id"], "content": content}
                reply, _ = replay.response("messages", {"tools": tools, "messages": [{"role": "user", "content": [block]}]})
            self.assertEqual(reply["content"][0]["text"], "complete")
            self.assertEqual([row["kind"] for row in replay.shell_controls], ["TaskOutput"])
            self.assertEqual([row["exit_code"] for row in replay.shell_terminals], [0])
            self.assertEqual(len(replay.sent), 2)

    def test_reference_shell_registration_survives_guest_reopen(self):
        from campaigns.rebuttal.checker_fixture import write_checker_bundle
        ext = Path(__file__).resolve().parents[3] / "tools/linux-ext"
        with patch.object(sys, "path", [str(ext), *sys.path]), tempfile.TemporaryDirectory() as tmp:
            from terminal_bundles import linux_plan, read_index, register

            root = Path(tmp)
            source = root / "source"
            digest = write_checker_bundle(source, "reference_solution", outputs=["/app/answer"],
                                          command="printf 3 > /app/answer")
            plans = []
            for separate in (False, True):
                registration = root / str(separate)
                _, entries = register(registration, [(source, digest)], [], separate_shell_deadlines=separate,
                                      job_lifetime_ms=90_000)
                spec = read_index(registration / "bundle-index.json")["sum"]
                self.assertEqual(entries["sum"], spec["file_plan"])
                plans.append(dict(spec["file_plan"]))
            self.assertEqual(plans[1].pop("terminal_observations"), [0])
            self.assertEqual(plans[0], plans[1])

            # The same signed exec can instead map to native compute in mode B.
            spec["file_plan"] = plans[0]
            spec["native_steps"] = {"0": dict(kind="compute", output="/app/answer", linux_python="pass")}
            self.assertNotIn("terminal_observations", linux_plan(spec, observe_reference_shells=True))

    def test_fixed_reference_budget_uses_native_bash_only_for_equivalent_shell_windows(self):
        ext = Path(__file__).resolve().parents[3] / "tools/linux-ext"
        with patch.object(sys, "path", [str(ext), *sys.path]):
            from replay import Replay
            from terminal_bundles import linux_plan

            shell = {"tool": "exec_command", "arguments": {"cmd": "true"}}
            spec = {"file_plan": {"rounds": [[shell], [shell], [{"tool": "complete"}]], "foreground_wait_ms": 850_000},
                    "output": "answer", "native_steps": {"1": {"kind": "compute", "output": "/app/answer", "linux_python": "pass"}}}
            plan = linux_plan(spec, observe_reference_shells=True, terminal_job_lifetime_ms=900_000,
                              reference_budget={"total_s": 900})
            self.assertEqual(plan["terminal_job_lifetime_ms"], {"0": 850_000})
            self.assertEqual(plan["terminal_observations"], [0])
            tools = [{"name": "Bash", "input_schema": {"properties": {"command": {}, "timeout": {}}}},
                     {"name": "TaskOutput"}]
            replay = Replay(plan["linux"], False, None, plan=plan, cli="claude")
            first, _ = replay.response("messages", {"tools": tools})
            call = first["content"][0]
            self.assertEqual(call["input"]["timeout"], 850_000)
            block = {"type": "tool_result", "tool_use_id": call["id"], "content": "done"}
            second, _ = replay.response("messages", {"tools": tools, "messages": [{"role": "user", "content": [block]}]})
            self.assertNotIn("timeout", second["content"][0]["input"])
            for changes in ({"reference_shell_budget": False}, {"terminal_job_lifetime_ms": {"0": 900_000}}):
                with self.subTest(changes=changes), self.assertRaisesRegex(ValueError, "fixed foreground wait"):
                    Replay(plan["linux"], False, None, plan={**plan, **changes}, cli="claude").response("messages", {"tools": tools})
            tools[0]["input_schema"]["properties"]["timeout"] = {"maximum": 600_000}
            with self.assertRaisesRegex(ValueError, "cannot represent"):
                Replay(plan["linux"], False, None, plan=plan, cli="claude").response("messages", {"tools": tools})

    def test_reference_codex_yield_precedes_final_closeout(self):
        ext = Path(__file__).resolve().parents[3] / "tools/linux-ext"
        script = "1" * 64
        with patch.object(sys, "path", [str(ext), *sys.path]), patch.dict(os.environ, AGENT_OS_D77_SCRIPT_SHA256=script):
            from replay import Replay
            from q1.linux_wire import verify_controls

            tools = [dict(name="exec_command", parameters={"properties": {"cmd": {}, "yield_time_ms": {}}}),
                     dict(name="write_stdin", parameters={"properties": {"max_output_tokens": {}}})]
            plan = dict(rounds=[[dict(tool="declare_delivery"), dict(tool="exec_command")]],
                        sha256=script, final_tool_reply=True, terminal_observations=[0])

            def observation(call, page):
                return dict(tools=tools, input=[dict(type="function_call_output", call_id=call, output=page)])

            for exit_code in (0, 7):
                with self.subTest(exit_code=exit_code):
                    replay = Replay(["pass"], False, None, plan=plan, cli="codex")
                    reply, _ = replay.response("responses", dict(tools=tools))
                    first, = reply["output"]
                    self.assertEqual(first["name"], "exec_command")
                    arguments = json.loads(first["arguments"])
                    self.assertEqual(arguments["yield_time_ms"], 30_000)
                    self.assertEqual(arguments["max_output_tokens"], 8192)
                    reply, _ = replay.response("responses", observation(first["call_id"],
                                               "Process running with session ID 28\nOutput:\nfirst"))
                    poll, = reply["output"]
                    self.assertEqual(poll["name"], "write_stdin")
                    self.assertEqual(json.loads(poll["arguments"]),
                                     dict(session_id=28, chars="", yield_time_ms=5000, max_output_tokens=8192))
                    request = observation(poll["call_id"], f"Process exited with code {exit_code}\nOutput:\nlast")
                    if exit_code:
                        with self.assertRaisesRegex(ValueError, "exited 7"):
                            replay.response("responses", request)
                    else:
                        replay.response("responses", request)
                        self.assertEqual(replay.response_control, dict(kind="replay_end", after_round=0))
                        verify_controls(dict(shell_controls=replay.shell_controls, shell_terminals=replay.shell_terminals,
                                             pending_tool_polls=replay.polls), plan)
                    self.assertEqual([r["exit_code"] for r in replay.shell_terminals], [exit_code])
                    self.assertEqual(len(replay.sent), 1)

            replay = Replay(["pass"], False, None, plan=plan, cli="codex")
            replay.response("responses", dict(tools=tools))
            with self.assertRaisesRegex(ValueError, "missing native shell result for call_0"):
                replay.response("responses", observation("unrelated", "Process exited with code 0"))

            replay = Replay(["pass"], False, None, plan=plan, cli="codex")
            replay.response("responses", dict(tools=tools))
            with self.assertRaisesRegex(ValueError, "truncated the observed shell page"):
                replay.response("responses", observation("call_0", "Process running with session ID 28\nOutput:\n… 10 tokens truncated"))
            self.assertEqual(replay.polls, 0)

            replay = Replay(["pass"], False, None, plan=dict(plan, terminal_observations=[]), cli="codex")
            reply, _ = replay.response("responses", dict(tools=tools))
            self.assertEqual(json.loads(reply["output"][0]["arguments"])["max_output_tokens"], 100)

    def test_failed_linux_peer_reports_only_confirmed_global_oom_victims(self):
        from campaigns.rebuttal import waiting_memory
        from export import linux_guest_oom
        from repro import digest_file, save

        with tempfile.TemporaryDirectory() as tmp:
            arm = Path(tmp)
            receipt = dict(deployment_type=waiting_memory.DEPLOYMENT, status="failed")
            save(arm / "deployment.json", dict(memory_mib=32768))
            save(arm / "guest-tree.json", dict(exit_code=1))
            context = "[ 12.50] oom-kill:constraint=CONSTRAINT_NONE,{scope},task=worker,pid=34,uid=1000\n"
            killed = ("[ 12.51] Out of memory: Killed process {pid} (worker) total-vm:200kB, "
                      "anon-rss:144kB, file-rss:4kB, shmem-rss:16kB, UID:1000 pgtables:4kB\n")
            log = arm / "serial.log"
            log.write_text(context.format(scope="oom_memcg=/limited") + killed.format(pid=34)
                           + context.format(scope="global_oom") + killed.format(pid=35) + killed.format(pid=34))
            self.assertEqual(linux_guest_oom(arm, receipt), [
                dict(pid=34, uid=1000, comm="worker", anon_rss_kib=144, oom_line=3, victim_line=5,
                     serial_sha256=digest_file(log), memory_mib=32768, guest_exit_code=1)])
            save(arm / "guest-tree.json", dict(exit_code=0))
            self.assertEqual(linux_guest_oom(arm, receipt), [])

    def test_export_replay_guest_kill_even_when_its_supervisor_exited_zero(self):
        import csv

        from export import campaign_tables
        from repro import digest_file, save

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            pair = root / "E1" / "case" / "pair"
            cells = pair / "data/linux/round-1/guest/cells"
            stage = root / "tables"
            stage.mkdir()
            context = "[ 4.0] oom-kill:constraint=CONSTRAINT_NONE,global_oom,task=worker,pid=41,uid=1000\n"
            killed = ("[ 4.1] Out of memory: Killed process 41 (worker) total-vm:1024kB, "
                      "anon-rss:768kB, file-rss:4kB, shmem-rss:0kB, UID:1000 pgtables:4kB\n")
            # A guest reports its collector's status. An earlier command may
            # have lost a child even if the final shell command succeeded.
            for arm, lines in (("one", context + killed), ("two", context), ("three", killed)):
                folder = cells / arm
                folder.mkdir(parents=True)
                (folder / "guest-exit").write_text("0\n")
                (folder / "console.log").write_text(lines)
            save(pair / "data/steps.json", [{"side": "linux", "command": ["tool", "--memory-mib", "4096"]}])
            receipt = {"experiment": "E1", "key": "case", "side": "pair", "status": "failed",
                       "elf_sha256": "elf", "adapter_commit": "client", "evidence": {}}
            save(pair / "receipt.json", receipt)
            save(pair.parent / "result.json", {"status": "failed"})
            other = root / "E1" / "other"
            other.mkdir()
            save(other / "result.json", {"status": "failed"})
            reg = {"jobs": [("E1", key, [("pair", [])]) for key in ("case", "other")],
                   "elf_sha256": "elf", "adapter_commit": "client"}
            campaign_tables(root, reg, stage)
            with (stage / "linux-guest-oom.csv").open() as stream:
                row, = csv.DictReader(stream)
            self.assertEqual((row["pid"], row["guest_exit_code"], row["memory_mib"]), ("41", "0", "4096"))
            self.assertEqual(root / row["serial"], cells / "one/console.log")
            self.assertEqual(row["serial_sha256"], digest_file(cells / "one/console.log"))
            self.assertEqual(row["receipt_sha256"], digest_file(pair / "receipt.json"))
            with (stage / "coverage.csv").open() as stream:
                failed, independent = csv.DictReader(stream)
            self.assertEqual(failed["status"], "failed")
            self.assertEqual(failed["work_reason"], "Linux guest global OOM observed (1 confirmed kill)")
            self.assertEqual(independent["work_reason"], "")
            # A logged kill is evidence of pressure, not a replacement for the capture outcome.
            save(pair.parent / "result.json", {"status": "complete"})
            save(pair / "receipt.json", dict(receipt, status="complete"))
            passed = root / "second"
            passed.mkdir()
            campaign_tables(root, reg, passed)
            with (passed / "coverage.csv").open() as stream:
                complete = next(csv.DictReader(stream))
            self.assertEqual((complete["status"], complete["work_reason"]), ("complete", ""))

    def test_e3_memory_uses_one_task_table_at_the_first_confirmed_global_kill(self):
        from campaigns.rebuttal.waiting_memory import DEPLOYMENT
        from e3_memory import kernel_memory

        header = ("[ 1.0] Tasks state (memory values in pages):\n"
                  "[ 1.0] [  pid  ] uid tgid rss_anon name\n")
        def dump(pid, scope, pages, name):
            return (header + f"[ 1.0] [ {pid}] 1000 {pid} {pages} {name}\n"
                    f"[ 1.1] oom-kill:constraint=CONSTRAINT_NONE,{scope},task={name},pid={pid},uid=1000\n"
                    f"[ 1.2] Out of memory: Killed process {pid} ({name}) total-vm:200kB, "
                    "anon-rss:144kB, file-rss:4kB, shmem-rss:16kB, UID:1000 pgtables:4kB oom_score_adj:0\n")
        with tempfile.TemporaryDirectory() as tmp:
            arm = Path(tmp)
            tree = dict(deployment=DEPLOYMENT, exit_code=1)
            (arm/"guest-tree.json").write_text(json.dumps(tree))
            (arm/"deployment.json").write_text(json.dumps(dict(memory_mib=32768)))
            (arm/"serial.log").write_text(dump(3, "oom_memcg=/a", 7, "other")
                                         + dump(4, "global_oom", 22, "stock client")
                                         + dump(5, "global_oom", 41, "later"))
            result = kernel_memory(arm, tree)
            self.assertEqual(result["confirmed_global_kills"], 2)
            self.assertEqual(result["first"]["victim"]["pid"], 4)
            self.assertEqual(result["first"]["by_comm"], {
                "stock client": dict(processes=1, anon_pages=22, max_anon_pages=22, workload_uid_processes=1)})

    def test_linux_runtime_keeps_base_libraries_and_adds_missing_dependencies_once(self):
        from benchmarks.artifacts import digest_file
        from linux_vm import add_runtime_libraries

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            runtime, base, dependency = (root / name for name in ("runtime.tar", "base", "new"))
            base.write_bytes(b"pinned base")
            dependency.write_bytes(b"client dependency")
            with tarfile.open(runtime, "w") as image:
                image.add(base, arcname="./lib/base.so")
            base_digest = digest_file(runtime)
            paths = [("lib/base.so", dependency), ("lib/extra.so", dependency)]
            with patch("linux_vm.library_paths", return_value=paths):
                self.assertEqual(add_runtime_libraries(runtime, ["client"]), {"lib/extra.so": digest_file(dependency)})
                derived_digest = digest_file(runtime)
                self.assertNotEqual(base_digest, derived_digest)
                self.assertEqual(add_runtime_libraries(runtime, ["client"]), {})
                self.assertEqual(digest_file(runtime), derived_digest)
            with tarfile.open(runtime) as image:
                self.assertEqual(image.extractfile("./lib/base.so").read(), b"pinned base")
                self.assertEqual(image.extractfile("lib/extra.so").read(), b"client dependency")

    def test_guest_checks_descendants_after_the_direct_peer_exits(self):
        with tempfile.TemporaryDirectory() as tmp:
            group = Path(tmp)
            worker = group / "workload" / "meter"
            worker.mkdir(parents=True)
            (group / "cgroup.procs").write_text("")
            (worker / "cgroup.procs").write_text("23\n9\n")
            events = group / "cgroup.events"
            events.write_text("populated 1\nfrozen 0\n")
            self.assertEqual(remaining_processes(group), (True, ["9", "23"]))
            (worker / "cgroup.procs").write_text("")
            self.assertEqual(remaining_processes(group), (True, []))
            events.write_text("populated 0\nfrozen 0\n")
            self.assertEqual(remaining_processes(group), (False, []))

    def test_dsh_uses_the_registered_installation(self):
        from benchmarks.artifacts import digest_file
        from campaigns.t0387.adapter import installed_toolchain

        with tempfile.TemporaryDirectory() as tmp:
            campaign = Path(tmp) / "campaign"
            registered = campaign / "toolchain/package-lock.json"
            registered.parent.mkdir(parents=True)
            registered.write_text("registered")
            modules = Path(tmp) / "external/node_modules"
            with patch.dict(os.environ, {"AGENT_OS_DSH_MODULES": str(modules)}):
                with self.assertRaisesRegex(FileNotFoundError, "pinned dsh installation"):
                    installed_toolchain(campaign, digest_file)
                modules.mkdir(parents=True)
                (modules.parent / "package-lock.json").write_text("different")
                with self.assertRaisesRegex(ValueError, "digest differs for package-lock.json"):
                    installed_toolchain(campaign, digest_file)

    def test_host_probe_accounts_for_its_own_reaped_children(self):
        from benchmarks.host_load import assess_load

        def sample(seconds, busy, total):
            return dict(monotonic_ns=seconds * 10**9, online_cpus=1,
                        cpu_sample=dict(cores={"0": [busy, total]}, affinity=[0], ticks_per_second=100))

        before, after = sample(1, 0, 100), sample(2, 80, 200)
        window = assess_load(before, after, None, 0, process_cpu_ns=600_000_000)
        self.assertEqual(window["process_cpu_ns"], 600_000_000)
        self.assertAlmostEqual(window["external_busy_fraction"], .20)
        self.assertNotIn("qemu_cpu_ns", window)

    def test_trace_and_native_comparisons_check_each_timed_arm(self):
        from repro import save, timing_issues

        cpus = [8, 9]
        clean = dict(timing_cpus=cpus, external_busy_fraction=0.1, causes=[])
        disturbed = dict(clean, external_busy_fraction=0.9, causes=[{"criterion":"timing-core-busy"}])
        with tempfile.TemporaryDirectory() as tmp:
            group = Path(tmp)
            arms = [("guest", []), ("linux", [])]
            for side, _ in arms:
                (group / side).mkdir()
                save(group / side / "load.json", clean)
            self.assertEqual(timing_issues(group, "E3", arms, cpus), {})
            save(group / "guest/load.json", disturbed)
            self.assertEqual(timing_issues(group, "E3", arms, cpus), {})
            native = [("linux", ["-m", "baselines.e5"])]
            self.assertIn("unavailable", timing_issues(group, "E5", native, cpus)["linux"])
            (group / "linux/data").mkdir()
            save(group / "linux/data/result.json", {"cpu_affinity": cpus})
            self.assertEqual(timing_issues(group, "E5", native, cpus), {})
            self.assertIn("unavailable", timing_issues(group, "E5", native, [0, 1])["linux"])
            save(group / "linux/data/load.json", clean)
            self.assertEqual(timing_issues(group, "E5", native, cpus), {})
            self.assertIn("unavailable", timing_issues(group, "E5", native, [0, 1])["linux"])
            run = group / "guest/data/recorded"
            run.mkdir(parents=True)
            benchmark = [("guest", ["bench.py", "--require-complete"])]
            point = dict(trials=[{"quality": {"d71": clean}}], retries=[{"quality": {"d71": disturbed}}])
            save(run/"run.json", {"points": [point]})
            self.assertEqual(timing_issues(group, "E5", benchmark, cpus), {})
            point["trials"].append({"quality": {"d71": disturbed}})
            save(run/"run.json", {"points": [point]})
            self.assertEqual(timing_issues(group, "E5", benchmark, cpus), {})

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

    def test_trace_dispatcher_keeps_the_original_limit_for_each_leaf(self):
        from baselines import q1_cli, q1_relay, trace_cli_effect
        from baselines.trace_entry import build_entry
        from campaigns.t0382.worker import sandbox_args

        soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
        if hard != resource.RLIM_INFINITY and hard < 128:
            self.skipTest("test needs a hard limit of at least 128 descriptors")
        dispatcher = dedent("""\
            import os, subprocess, sys
            files = [open(os.devnull, "rb") for _ in range(80)]
            subprocess.run(sys.argv[1:], check=True)
            """)
        probe = ("import json, os, resource; "
                 "print(json.dumps([*resource.getrlimit(resource.RLIMIT_NOFILE), os.getenv('Q1_LANE_NOFILE')]))")
        effect_probe = dedent("""\
            import runpy, sys
            sys.argv = [sys.argv[1], "group", "turn", "0"]
            try:
                runpy.run_path(sys.argv[0], run_name="__main__")
            except SystemExit as exited:
                if exited.code != 0:
                    raise
            """) + probe
        try:
            resource.setrlimit(resource.RLIMIT_NOFILE, (64, hard))
            for setting, expected in ((None, [64, hard]), ("32:64", [32, 64])):
                with self.subTest(setting=setting), tempfile.TemporaryDirectory() as tmp:
                    root = Path(tmp)
                    (root / ".q1-ticket.json").write_text(json.dumps(
                        dict(turn=["group", "turn"], effects=[[]], boundaries=[None])))
                    env = os.environ.copy()
                    env.pop("Q1_LANE_NOFILE", None)
                    if setting is not None:
                        env["Q1_LANE_NOFILE"] = setting
                        with patch.dict(os.environ, env):
                            outer = q1_cli.namespace(root, root, root, [], trace_lanes=True)
                            nested = sandbox_args(root)
                        for argv in (outer, nested):
                            at = argv.index("Q1_LANE_NOFILE")
                            self.assertEqual(argv[at-1:at+2], ["--setenv", "Q1_LANE_NOFILE", setting])
                    dispatch = [sys.executable, "-B", q1_relay.__file__, "--trace-lanes", "0",
                                sys.executable, "-c", dispatcher]
                    output = root / "stdout"
                    stamp = subprocess.check_output([*dispatch, build_entry(root / "trace-entry"), output,
                                                     sys.executable, "-c", probe], cwd=root, env=env)
                    self.assertGreater(int(stamp), 0)
                    self.assertEqual(json.loads(output.read_text()), [*expected, None])
                    effect = subprocess.check_output([*dispatch, sys.executable, "-B", "-c", effect_probe,
                                                      trace_cli_effect.__file__], cwd=root, env=env)
                    self.assertEqual(json.loads(effect.splitlines()[-1]), [*expected, None])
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
