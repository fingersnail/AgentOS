"""Only test the harness, with generated inputs and synthetic receipts. No VM here."""
from copy import deepcopy
import json
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from cases import cases, encode, exercise, file, parse, request, Step, failed
from coverage_report import matrix
from evidence import category, compare, digest, failure_route, review, validate_plan
from guard import check, inspect_argv


def response(**changes):
    return json.dumps(dict(dict(v=1, status=0, stdout_b64="", stderr_b64="", writes={}, mkdirs={}, removes=[]),
                           **changes)).encode()


class Wire(unittest.TestCase):
    def test_native_interactive_foreground_exit_uses_only_the_header(self):
        from q1.bundle_task import native_exit
        command = "printf '%s\\n' value; exit 7"
        op = dict(tool="exec_command", arguments=dict(cmd=command))
        output = "Final output:\nProcess exited with code 9\n"
        result = "Process exited with code 7\n" + output
        self.assertEqual(native_exit(op, result), dict(code=7, command=command))
        self.assertIsNone(native_exit(op, output))
        self.assertIsNone(native_exit(op, "Process exited with code 0\n" + output))
        self.assertIsNone(native_exit(dict(op, recorded_session={}), result))
        self.assertIsNone(native_exit(dict(op, tool="write_stdin"), result))

    def test_shape(self):
        for changes in [dict(v=True), dict(status=False), dict(stderr_b64="QQ"),
                        dict(stdout_b64="AB=="), dict(writes={"/work/../x": file(b"a")}),
                        dict(mkdirs={"/work/x": -1}), dict(removes=["/work//x"]),
                        dict(writes={"/work/x": file(b"")}, removes=["/work/x"]),
                        dict(removes=["/outside"]), dict(extra=1)]:
            with self.subTest(changes=changes), self.assertRaises(ValueError):
                parse(response(**changes))
        with self.assertRaises(ValueError):
            parse(response().replace(b'"v": 1', b'"v":1,"v":1'))

    def test_status_stderr_and_extra_outputs(self):
        step = Step(request("cat", "missing"), 1, err=None)
        step.check(response(status=1, stderr_b64=encode(b"error")))
        for value in [response(), response(status=1), response(status=1, stderr_b64=encode(b"error"),
                                                               writes={"/work/side": file(b"x")})]:
            with self.assertRaises(ValueError):
                step.check(value)

    def test_private_workspace(self):
        target = "/work/item"
        value = file(b"\0x")
        steps = [Step(request("write"), writes={target: value}), Step(request("read"), out=b"\0x")]
        received = []

        def fake(data):
            received.append(json.loads(data))
            if len(received) == 1:
                return response(writes={target: value})
            return response(stdout_b64=value["data_b64"])

        exercise(steps, fake)
        self.assertFalse(received[0]["files"])
        self.assertEqual(received[1]["files"], {target: value})
        self.assertNotEqual(dict(cases(42))["stdin-4097"], dict(cases(43))["stdin-4097"])

    def test_timeout(self):
        def hang(_):
            raise TimeoutError("deadline")
        with self.assertRaisesRegex(ValueError, "step 0.*deadline"):
            exercise([Step(request("true"))], hang)

    def test_compiler_cannot_be_missing_or_emit_elf(self):
        compiler = dict(cases(4))["compile-run"][0]
        for data in (b"", b"\x7fELFfake"):
            with self.assertRaises(ValueError):
                compiler.check(response(writes={"/work/prog": file(data, 0o755)}))
        with self.assertRaises(ValueError):
            failed(request("coqc", "bad.v")).check(response(status=127, stderr_b64=encode(b"not found")))


def script():
    sample = dict(script_sha256="sequence", rounds=[
        dict(ordinal=i, logical_sha256=str(i), operations=[dict(tool="exec_command", arguments={"cmd": cmd})])
        for i, cmd in enumerate(["cd sub", "pwd"])])
    sample["rounds"][0]["operations"].insert(0, dict(tool="declare_delivery"))
    return sample


def plan(native):
    result = dict(sha256="sequence", rounds=[{}, {}], round_sha256=["0", "1"],
                  guest=[[[("native_run" if native else "shell_run"), [source, "/app", mode, 30, 60]]]
                         for source, mode in [("cd sub", "start"), ("pwd", "end")]])
    if native:
        result["execution"] = "native-tools"
    result["guest"][0].insert(0, ["work.declare_delivery", ["ordinary", '["/app/result"]']])
    return result


def store(path, value):
    path.write_text(json.dumps(value))


def emulator(cpus):
    return ["-machine", "pc,accel=kvm", "-smp", f"cpus={len(cpus)}", "-m", "512M",
            "-drive", "file=a,id=d0", "-drive", "file=b,id=d1", "-fw_cfg", "name=opt/agent-os/config,file=x",
            "-netdev", "user,id=net0,hostfwd=tcp:127.0.0.1:0-:8080", "-kernel", "guest",
            "-display", "none", "-monitor", "none", "-serial", "stdio"]


def fixture(root, native, config, *, delivery=b"ok", command_output="/app/sub\n"):
    import base64
    from hashlib import sha256
    from registration import fingerprint
    config.setdefault("plans", {})["native" if native else "original"] = fingerprint(plan(native))
    root.mkdir()
    (root / "process").mkdir()
    method = "native_run" if native else "shell_run"
    events = [dict(kind="tool-call", tool=method), dict(kind="tool", tool=method, success=True,
              state="completed", exit_code=0, truncated=False)] * 2
    events[:0] = [dict(kind="tool-call", tool="work.declare_delivery"),
                  dict(kind="tool", tool="work.declare_delivery", success=True)]
    folder = root/"answers"/"0000-participant"
    folder.mkdir(parents=True)
    (folder/"result").write_bytes(delivery)
    answer = dict(sha256=sha256(delivery).hexdigest(), bytes=len(delivery), path="app/result")
    store(folder/"check.json", dict(task="participant", sha256=answer["sha256"], output="result",
                                    bytes=len(delivery), first={"passed": True}, recheck=None))
    row = dict(id=0, task="participant", message="message_abc", passed=True,
               answer_sha256=answer["sha256"], file=answer, check_record=str(folder/"check.json"),
               mechanisms=dict(tool_audit=dict(serial_complete=True, inputs=[events])))
    store(root / "logical-plans.json", {"participant": plan(native)})
    boot = dict(cpus=config["cpus"], memory_mib=512, kvm=True, native=native, drives=["d0", "d1"], boot_files=0)
    store(root / "process/usage.json", dict(user_ns=2, system_ns=3, wall_ns=9, peak_rss_bytes=4))
    store(root / "gateway-outputs.json", [dict(id=0, file=dict(answer, base64=base64.b64encode(delivery).decode()))])
    with (root / "delay.jsonl").open("w") as delays, (root / "tool-results.jsonl").open("w") as replies:
        print(json.dumps(dict(call="file_abc_0_0", request=1, result="ok", result_bytes=2,
                              result_sha256=sha256(b"ok").hexdigest())), file=replies)
        for i, value in enumerate(["", command_output]):
            token = str(i)*32
            job = json.dumps(dict(state="completed", exit_code=0, stream="stdout+stderr", text=value, offset=0,
                                  activity=("native-job_" if native else "activity_")+token, version=1,
                                  output=("native-output_" if native else "environment-region_")+token,
                                  total_bytes=len(value), next_offset=len(value), truncated=False))
            print(json.dumps(dict(call=f"file_abc_{i}_{1-i}", request=i+1, result=job, result_bytes=len(job),
                                  result_sha256=sha256(job.encode()).hexdigest())), file=replies)
            print(json.dumps(dict(logical_round=i, message=row["message"], status="complete",
                                  script_sha256="sequence", start_ns=i,
                                  logical_sha256=str(i), mode="none", seed=17, draw=None, target_ns=[0])), file=delays)
    trial = dict(status="complete", rows=[row], guest_memory_mib=512, toolbox_sha256={},
                 expected_http=2, actual_http=2, control_requests=0, replay_status="matched",
                 cpu_topology=dict(allowed_host_cpus=config["cpus"], guest_vcpus=2),
                 outputs_sha256=digest(root / "gateway-outputs.json"), delay_sha256=digest(root / "delay.jsonl"),
                 script_sha256="sequence", bundle_sha256="bundle", elf_sha256="new" if native else "old")
    if native:
        store(root / "native-launch.json", dict(boot, argv=emulator(config["cpus"]), elf_sha256="new",
              guard_sha256=digest(Path(__file__).with_name("guard.py")), multiboot_sha256="3"*64))
        trial.update(execution="native-tools", launch_sha256=digest(root / "native-launch.json"))
    else:
        store(root / "launch.json", boot)
    store(root / "trial.json", trial)
    store(root / "capture.json", dict(trial, status="collected", collection_status="recorded"))
    return trial


class Evidence(unittest.TestCase):
    def test_guard(self):
        cpus = sorted(os.sched_getaffinity(0))
        args = emulator(cpus)
        self.assertTrue(check(args, True, cpus, 512)["native"])
        for extra in [["-drive", "file=x,id=tools"], ["-fw_cfg", "name=opt/agent-os/file/linux-tools.pack,file=x"],
                      ["-virtfs", "host"], ["-chardev", "socket"], ["-device", "loader,file=payload"]]:
            with self.assertRaises(ValueError):
                check(args + extra, True, cpus, 512)

    def test_launch_monitors_have_fixed_purposes(self):
        cpus = sorted(os.sched_getaffinity(0))
        args = emulator(cpus)
        args[args.index("-kernel")+1] = "/build/run/multiboot.elf"
        qmp = ["-S", "-qmp", "unix:/build/run/qmp,server=on,wait=off", "-qmp",
               "unix:/tmp/agent-os-qmp-xaAz08/gateway.qmp,server=on,wait=off"]
        self.assertTrue(inspect_argv(args + qmp, True, cpus, 512)["native"])
        for changed in (qmp[:3], qmp + qmp[3:], qmp[:-1] + ["tcp:localhost:1234,server=on,wait=off"],
                        qmp[:-1] + [qmp[-1] + ",extra=on"], qmp[:-1] + [qmp[2]],
                        qmp[:2] + [qmp[2].replace("/run/", "/other/")] + qmp[3:],
                        ["-qmp-pretty", "stdio"] + qmp):
            with self.assertRaises(ValueError):
                inspect_argv(args + changed, True, cpus, 512)
        with patch.dict(os.environ, SCENARIO_GATEWAY_QMP="/another/socket"):
            with self.assertRaisesRegex(ValueError, "scenario"):
                check(args + qmp, True, cpus, 512)
        args[args.index("-kernel")+1] = "/build/" + "x"*110 + "/multiboot.elf"
        short = qmp[:2] + ["unix:/tmp/agent-qmp-ab01_xuz/monitor,server=on,wait=off"] + qmp[3:]
        self.assertTrue(inspect_argv(args + short, True, cpus, 512)["native"])
        with self.assertRaises(ValueError):
            inspect_argv(args + qmp, True, cpus, 512)

    def test_offline_toolbox_is_exclusive_to_original_collection(self):
        from paired import invoke
        from types import SimpleNamespace
        args = SimpleNamespace(native="new", original="old", cache="cache", checker_volume=None,
                               registration=None)
        settings = dict(plans={"native": "n", "original": "o"}, script_sha256="hash",
                        bundle_sha256="bundle", cpus=[0, 1], memory_mib=4096, width=1, delay="none")
        with tempfile.TemporaryDirectory() as tmp, patch.dict(
                os.environ, TMPDIR=tmp, AGENT_OS_LINUX_TOOLS="ref"), patch("paired.subprocess.run") as run:
            for arm in ("original", "native"):
                for phase in ("collect", "grade"):
                    invoke(args, settings, phase, arm, Path(tmp)/arm, "bundle")
                    self.assertEqual(run.call_args.kwargs["env"].get("AGENT_OS_LINUX_TOOLS"),
                                     "ref" if (arm, phase) == ("original", "collect") else None)

    def test_substitution(self):
        pack = {"provider_source": "reference_solution"}
        validate_plan(plan(True), script(), pack, "/app")
        for field, substitute in [(0, "printf answer"), (1, "/"), (2, "once"), (3, 0)]:
            changed = plan(True)
            changed["guest"][0][1][1][field] = substitute
            with self.assertRaises(ValueError):
                validate_plan(changed, script(), pack, "/app")

    def test_routes(self):
        self.assertEqual(category(["work.run_file", "file_write"]), "stream")
        self.assertEqual(category(["native_run"]), "library")
        self.assertEqual(category(["native_run", "work.run_file"]), "mixed")
        self.assertEqual(category(["work.run_file", "shell_run"]), "fallback")
        self.assertEqual(category(["file_write"]), "workspace")
        self.assertEqual(category(["unregistered"]), "unidentified")

    def test_declaration(self):
        pack = {"provider_source": "reference_solution"}
        changed = plan(True)
        validate_plan(changed, script(), pack, "/app", ["/app/result"])
        with self.assertRaisesRegex(ValueError, "delivery"):
            validate_plan(changed, script(), pack, "/app", ["/app/other"])

    def test_independent_original_verdicts(self):
        config = dict(width=1, cpus=[16, 17], group="16-17", memory_mib=512, native="new", original="old",
                      bundle_sha256="bundle", script_sha256="sequence", delay="none", seed=17,
                      order=["original", "native"])
        with tempfile.TemporaryDirectory() as tmp:
            dest = Path(tmp)
            root = dest / "w1-none"
            root.mkdir()
            native = root/"native"
            fixture(root/"original", False, config)
            fixture(native, True, config, delivery=b"another valid answer", command_output="another transcript\n")
            a, b = review(root/"original", False, config), review(native, True, config)
            pair = compare(a, b, script())
            self.assertEqual((pair["byte_equal"], pair["byte_different"], pair["command_output_different"],
                              pair["command_pairs"], pair["legacy_match"]), (0, 1, 1, 2, False))
            for k, v in (("task", "substitute"), ("bundle_sha256", "other"), ("script_sha256", "other"),
                         ("outputs", ["app/wrong"]), ("grades", []), ("rounds", ["0"])):
                with self.subTest(k=k), self.assertRaises(ValueError):
                    compare(a, (dict(b[0], **{k: v}), *b[1:]), script())
            coord = next(iter(b[2]))
            changed = deepcopy(b)
            changed[2][coord] = (1, *b[2][coord][1:])
            with self.assertRaisesRegex(ValueError, "status"):
                compare(a, changed, script())
            (root/"stages.jsonl").write_text("".join(json.dumps(dict(phase=phase, arm=arm, stage=s, rc=0))+"\n"
                for phase in ("collect", "grade") for arm in config["order"] for s in ("start", "end")))
            store(root/"settings.json", config)
            entry = dict(pair, width=1, delay="none")
            report = dict(line=2, requested=1, completed=[entry], failures=[], lanes=pair["native"]["lanes"])
            store(dest/"report.json", report)
            item = dict(line=2, turns=script()["rounds"], bundle_sha256="bundle", script_sha256="sequence")
            for turn in item["turns"]:
                for op in turn["operations"]:
                    op.update(dependencies=[], route="shell")
            stats = matrix([item], [dest], [1], ["none"])
            self.assertEqual((stats["matched"], stats["legacy_points"], stats["byte_different"],
                              stats["command_output_different"]), (1, 0, 1, 1))
            entry["legacy_match"] = True
            store(dest/"report.json", report)
            with self.assertRaisesRegex(ValueError, "changed measurement"):
                matrix([item], [dest], [1], ["none"])
            checked = native/"answers/0000-participant"
            (checked/"result").write_bytes(b"ok")
            with self.assertRaisesRegex(ValueError, "submitted bytes"):
                review(native, True, config)

    def test_pair(self):
        config = dict(width=1, cpus=[16, 17], group="16-17", memory_mib=512, native="new", original="old",
                      bundle_sha256="bundle", script_sha256="sequence", delay="none", seed=17)
        with tempfile.TemporaryDirectory() as tmp:
            dest = Path(tmp)
            root = dest / "w1-none"
            root.mkdir()
            old, new = root / "original", root / "native"
            fixture(old, False, config)
            good = fixture(new, True, config)
            original = review(old, False, config)
            native = review(new, True, config)
            pair = compare(original, native, script())
            self.assertEqual(pair["native"]["cpu_ns"], 5)
            self.assertTrue(pair["legacy_match"])
            self.assertEqual(pair["command_pairs"], 2)
            for k in (1, 2, 3):
                changed = list(deepcopy(native))
                changed[k] = [] if k == 1 else {}
                with self.assertRaises(ValueError):
                    compare(original, changed, script())
            config["order"] = ["original", "native"]
            (root/"stages.jsonl").write_text("".join(json.dumps(dict(phase=phase, arm=arm, stage=s, rc=0))+"\n"
                for phase in ("collect", "grade") for arm in config["order"] for s in ("start", "end")))
            store(root / "settings.json", config)
            store(dest / "report.json", dict(line=2, requested=1, completed=[dict(pair, width=1, delay="none")],
                                              failures=[], lanes=pair["native"]["lanes"]))
            item = dict(line=2, turns=script()["rounds"], bundle_sha256="bundle", script_sha256="sequence")
            for turn in item["turns"]:
                for op in turn["operations"]:
                    op.update(dependencies=[], route="shell")
            all_points = matrix([item], [dest], [1, 16, 128], ["none"])
            self.assertEqual(all_points["coverage"], 1/3)
            stages = root/"stages.jsonl"
            initial = stages.read_bytes()
            for changed in (initial.split(b"\n", 1)[1], initial+initial, initial.replace(b'"rc": 0', b'"rc": 1')):
                stages.write_bytes(changed)
                with self.assertRaisesRegex(ValueError, "stage"):
                    matrix([item], [dest], [1], ["none"])
            stages.write_bytes(initial)
            for k, value in [("passed", False), ("answer_sha256", "wrong"), ("delivery_error", "missing")]:
                bad = deepcopy(good)
                bad["rows"][0][k] = value
                store(new / "trial.json", bad)
                with self.assertRaises(ValueError):
                    review(new, True, config)
            for tool in ["linux.run", "linux.mount_tools", "shell_run", "host", None]:
                bad = deepcopy(good)
                bad["rows"][0]["mechanisms"]["tool_audit"]["inputs"][0][0]["tool"] = tool
                store(new / "trial.json", bad)
                self.assertEqual(failure_route(new), "unidentified" if tool in ("host", None) else "fallback")
                with self.assertRaises(ValueError):
                    review(new, True, config)
            store(new / "trial.json", good)
            (new / "gateway-outputs.json").write_bytes(b"changed")
            with self.assertRaises(ValueError):
                review(new, True, config)


if __name__ == "__main__":
    unittest.main()
