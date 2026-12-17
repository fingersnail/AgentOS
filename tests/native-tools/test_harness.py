"""Only test the harness, with generated inputs and synthetic receipts. No VM here."""
from copy import deepcopy
import json
import os
from pathlib import Path
import tempfile
import unittest

from cases import cases, encode, exercise, file, parse, request, Step, failed
from coverage_report import matrix
from evidence import category, compare, digest, failure_route, review, validate_plan
from guard import check


def response(**changes):
    return json.dumps(dict(dict(v=1, status=0, stdout_b64="", stderr_b64="", writes={}, mkdirs={}, removes=[]),
                           **changes)).encode()


class Wire(unittest.TestCase):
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
    return dict(script_sha256="sequence", rounds=[
        dict(ordinal=i, logical_sha256=str(i), operations=[dict(tool="exec_command", arguments={"cmd": cmd})])
        for i, cmd in enumerate(["cd sub", "pwd"])])


def plan(native):
    result = dict(sha256="sequence", rounds=[{}, {}], round_sha256=["0", "1"],
                  guest=[[[("native_run" if native else "shell_run"), [source, "/app", mode, 30, 60]]]
                         for source, mode in [("cd sub", "start"), ("pwd", "end")]])
    if native:
        result["execution"] = "native-tools"
    return result


def store(path, value):
    path.write_text(json.dumps(value))


def fixture(root, native, config):
    from hashlib import sha256
    root.mkdir()
    (root / "process").mkdir()
    method = "native_run" if native else "shell_run"
    events = [dict(kind="tool-call", tool=method), dict(kind="tool", tool=method, success=True)] * 2
    row = dict(id=0, message="message_abc", passed=True, answer_sha256="answer", file=dict(sha256="answer"),
               mechanisms=dict(tool_audit=dict(serial_complete=True, inputs=[events])))
    store(root / "logical-plans.json", {"participant": plan(native)})
    store(root / "launch.json", dict(cpus=config["cpus"], memory_mib=512, kvm=True, native=native,
                                     drives=["d0", "d1"], boot_files=0))
    store(root / "process/usage.json", dict(user_ns=2, system_ns=3, wall_ns=9, peak_rss_bytes=4))
    store(root / "gateway-outputs.json", [{}])
    with (root / "delay.jsonl").open("w") as delays, (root / "tool-results.jsonl").open("w") as replies:
        for i, value in enumerate(["", "/app/sub\n"]):
            job = json.dumps(dict(state="completed", exit_code=0, stream="stdout+stderr", text=value, offset=0,
                                  total_bytes=len(value), next_offset=len(value), truncated=False))
            print(json.dumps(dict(call=f"file_abc_{i}_0", result=job, result_bytes=len(job),
                                  result_sha256=sha256(job.encode()).hexdigest())), file=replies)
            print(json.dumps(dict(logical_round=i, message=row["message"], status="complete",
                                  logical_sha256=str(i), mode="none", seed=17, draw=None, target_ns=[0])), file=delays)
    trial = dict(status="complete", rows=[row], guest_memory_mib=512, toolbox_sha256={},
                 cpu_topology=dict(allowed_host_cpus=config["cpus"], guest_vcpus=2),
                 outputs_sha256=digest(root / "gateway-outputs.json"), delay_sha256=digest(root / "delay.jsonl"),
                 script_sha256="sequence", bundle_sha256="bundle", elf_sha256="new" if native else "old")
    store(root / "trial.json", trial)
    store(root / "capture.json", dict(trial, status="collected", replay_status="matched"))
    return trial


class Evidence(unittest.TestCase):
    def test_guard(self):
        cpus = sorted(os.sched_getaffinity(0))
        args = ["-machine", "pc,accel=kvm", "-smp", f"cpus={len(cpus)}", "-m", "512M",
                "-drive", "file=a,id=d0", "-drive", "file=b,id=d1", "-fw_cfg", "name=opt/agent-os/config,file=x",
                "-netdev", "user,id=net0,hostfwd=tcp:127.0.0.1:0-:8080"]
        self.assertTrue(check(args, True, cpus, 512)["native"])
        for extra in [["-drive", "file=x,id=tools"], ["-fw_cfg", "name=opt/agent-os/file/linux-tools.pack,file=x"],
                      ["-virtfs", "host"], ["-chardev", "socket"], ["-device", "loader,file=payload"]]:
            with self.assertRaises(ValueError):
                check(args + extra, True, cpus, 512)

    def test_substitution(self):
        pack = {"provider_source": "reference_solution"}
        validate_plan(plan(True), script(), pack, "/app")
        for field, substitute in [(0, "printf answer"), (1, "/"), (2, "once"), (3, 0)]:
            changed = plan(True)
            changed["guest"][0][0][1][field] = substitute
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
        changed["guest"][0].insert(0, ["work.declare_delivery", ["ordinary", '["/app/result"]']])
        validate_plan(changed, script(), pack, "/app", ["/app/result"])
        with self.assertRaisesRegex(ValueError, "delivery"):
            validate_plan(changed, script(), pack, "/app", ["/app/other"])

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
            self.assertEqual(pair["command_pairs"], 2)
            for k in (1, 2, 3):
                changed = list(deepcopy(native))
                changed[k] = [] if k == 1 else {}
                with self.assertRaises(ValueError):
                    compare(original, changed, script())
            store(root / "settings.json", config)
            store(dest / "report.json", dict(line=2, requested=1, completed=[dict(pair, width=1, delay="none")],
                                              failures=[], lanes=pair["native"]["lanes"]))
            item = dict(line=2, turns=script()["rounds"], bundle_sha256="bundle", script_sha256="sequence")
            for turn in item["turns"]:
                turn["operations"][0].update(dependencies=[], route="shell")
            all_points = matrix([item], [dest], [1, 16, 128], ["none"])
            self.assertEqual(all_points["coverage"], 1/3)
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
