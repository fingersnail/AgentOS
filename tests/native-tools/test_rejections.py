"""Generated inputs only. No VM, workload, recording or checker is run."""
from copy import deepcopy
from hashlib import sha256
import json
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

from cases import encode
from evidence import digest, read, records
from receipts import CommandUnavailable, pages
from registration import fingerprint
from expected_rejections import bind, verify
from test_harness import fixture, store


def sha(data):
    return sha256(data.encode()).hexdigest()


def trace(words, code, tool, reason=None, *, after=None, child=None, before=None):
    def invocation(i, parent, name, argv, status, nested=()):
        start = dict(kind="enter", id=i, parent=parent, tool=name, route="core",
                     attempt=1, implemented=status == 0, interface="workspace")
        if argv:
            wire = b"native-argv-v1\0"
            for arg in argv:
                wire += len(arg.encode()).to_bytes(8, "little") + arg.encode()
            start.update(argc=len(argv), argv_sha256=sha256(wire).hexdigest())
            if status:
                start["resolution"] = reason
        return [start, *nested, dict(kind="return", id=i, status=status)]

    index = 1
    parts = []
    if before:
        parts.extend(invocation(index, 0, before[0], before, 0))
        index += 1
    nested = invocation(index+1, index, child[0], child, 0) if child else []
    parts.extend(invocation(index, 0, tool, words, code, nested))
    if after:
        parts.extend(invocation(index+1+bool(child), 0, after[0], after, 0))
    return invocation(0, None, "bash", [], 0 if after else code, parts)


class Rejections(unittest.TestCase):
    def setUp(self):
        tmp = TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.data = self.root/"original"
        self.bundle = self.root/"source"
        self.blobs = self.bundle/"blobs"
        self.blobs.mkdir(parents=True)
        self.candidate = dict(agentos_sha="a"*40, wagent_sha="b"*40, elf_sha256="e"*64,
                              multiboot_sha256="3"*64, cpus=[16, 17], memory_mib=512,
                              width=1, delay="none", seed=17)
        self.name = "/app/demo"
        self.commands = ["ls /app && inspect /app/demo && cat /app/demo",
                         '/app/demo; echo "status=$?"', 'chmod u+x /app/demo && /app/demo; echo "status=$?"']
        self.outputs = ["/bin/bash: line 1: inspect: command not found\n",
                        "/bin/bash: line 1: /app/demo: Permission denied\nstatus=126\n", "done\nstatus=0\n"]
        self.good = {"0/1": "demo text\n", "1/0": "done\nstatus=0\n"}
        turns = [dict(ordinal=i, logical_sha256=sha(str(i)), status="ok", http_status=200,
                      operations=[dict(tool="exec_command", arguments=dict(cmd=c), call_id=str(i))],
                      tool_results=[]) for i, c in enumerate(self.commands)]
        turns.append(dict(ordinal=3, logical_sha256=sha("3"), status="ok", http_status=200,
                          operations=[dict(tool="complete")], tool_results=[]))
        for i, code in enumerate((127, 0, 0)):
            turns[i+1]["tool_results"] = deepcopy(turns[i]["tool_results"])
            turns[i+1]["tool_results"].append(dict(call_id=str(i), type="function_call_output",
                output=f"Process exited with code {code}\nOutput:\n"+self.outputs[i]))
        sequence = fingerprint([{k: t[k] for k in ("status", "http_status", "logical_sha256")} for t in turns])
        self.tape = dict(task="participant", commit="x", script_sha256=sequence, rounds=turns,
                         artifacts={"/app/result": dict(mode=0o640, sha256=sha("ok"), bytes=2)},
                         initial=dict(snapshot_sha256=sha("snapshot")))
        contents = "#!/bin/sh\necho done\n"
        self.tape["artifacts"][self.name] = dict(mode=0o744, bytes=len(contents), sha256=sha(contents))
        (self.blobs/sha(contents)).write_text(contents)
        self.pack = dict(task="participant", commit="x", provider_source="recorded",
                         snapshot_sha256=sha("snapshot"), initial={self.name: sha(contents)},
                         layout=dict(files={self.name: 0o644}, directories={"/app": 0o755}))
        fixture(self.data, True, dict(cpus=[16, 17], native="e"*64, original="unused"))
        launch = self.data/"native-launch.json"
        store(launch, dict(read(launch), elf_sha256=self.candidate["elf_sha256"]))
        self.plan = read(self.data/"logical-plans.json")["participant"]
        gateway = self.data/"gateway-outputs.json"
        body = json.dumps(dict(format="workspace-v2", entries=[
            dict(kind="directory", path="/app", mode=0o755, length=0),
            dict(kind="file", path="/app/result", mode=0o640, length=2, base64=encode(b"ok"))]))
        self.file = dict(format="workspace-v2", path="app/result", sha256=sha(body), bytes=len(body), input="one")
        store(gateway, [dict(id=0, message="message_abc", reply="end",
                             file=dict(self.file, base64=encode(body.encode())))])
        self.plan.update(sha256=sequence, round_sha256=[t["logical_sha256"] for t in turns],
                         shell_exit_codes={"0/1": 127}, terminal_observations=["0/1", "1/0", "2/0"])
        self.plan["guest"].extend([deepcopy(self.plan["guest"][1]), []])
        self.plan["rounds"].extend([{}, {}])
        for i in (0, 1, 2):
            self.plan["guest"][i][-1][1][:3] = [self.commands[i], "/app", "once"]
        self.bound = self.prepare()
        self.pin = fingerprint(self.bound)
        self.capture()
        self.controls = {}
        for key, spec in self.bound["controls"].items():
            self.control(key, spec)

    def prepare(self, path="/usr/bin:/bin"):
        self.pack["script"] = sha(json.dumps(self.tape))
        store(self.blobs/self.pack["script"], self.tape)
        self.pack["blobs"] = [self.pack["script"], *self.pack["initial"].values()]
        store(self.bundle/"bundle.json", self.pack)
        # Isolate the gateway's catalogue lookup, which requires a registered task.
        with patch("expected_rejections.plans", return_value={"native": self.plan}):
            return bind(self.bundle, bundle_sha256=digest(self.bundle/"bundle.json"),
                        script_sha256=self.tape["script_sha256"], candidate=self.candidate,
                        path=path,
                        positive_outputs={k: sha(v) for k, v in self.good.items()})

    def test_search_miss_requires_original_path_without_native_bin(self):
        with self.assertRaisesRegex(ValueError, "unproven path miss"):
            self.prepare(path="/usr/bin:/native/bin:/bin")

    def capture(self):
        store(self.data/"logical-plans.json", {"participant": self.plan})
        cap = read(self.data/"capture.json")
        row = cap["rows"][0]
        row.update(session_status="complete", file=self.file, reply="end", answer_sha256=self.file["sha256"])
        row["mechanisms"]["input"] = "one"
        log = row["mechanisms"]["tool_audit"]
        log["inputs"][0] = serial = []
        log["native_dispatch"] = dict(complete=True, jobs=[])
        trees = [trace(["inspect", self.name], 127, "inspect", "not-found", before=["ls", "/app"]),
                 trace([self.name], 126, "lookup", "not-executable", after=["echo", "status=126"]),
                 trace([self.name], 0, "script", before=["chmod", "u+x", self.name],
                       child=["echo", "done"], after=["echo", "status=0"])]
        items = list(records(self.data/"tool-results.jsonl"))
        items[0].update(result="[]", result_bytes=2, result_sha256=sha("[]"))
        items.append(dict(items[-1], call="file_abc_2_0", request=3))
        delays = list(records(self.data/"delay.jsonl"))
        delays.extend(dict(delays[1], logical_round=i, start_ns=i) for i in (2, 3))
        for i, group in enumerate(self.plan["guest"]):
            serial.append(dict(kind="request"))
            delays[i].update(script_sha256=self.plan["sha256"], logical_sha256=self.plan["round_sha256"][i])
            for j, (tool, args) in enumerate(group):
                types = [["text", len(s.encode())] if isinstance(s, str) else ["u64"] for s in args]
                serial.append(dict(kind="tool-call", tool=tool, tool_id=2 if tool == "native_run" else 1,
                                   arguments=types))
                end = dict(kind="tool", tool=tool, success=True, tool_id=serial[-1]["tool_id"])
                serial.append(end)
                if tool == "native_run":
                    code = 0 if i else 127
                    end.update(state="completed", exit_code=code, truncated=False,
                               error_class="process_exit" if code else None)
                    item = items[i+1]
                    job = json.loads(item["result"])
                    size = len(self.outputs[i])
                    job.update(text=self.outputs[i], total_bytes=size, next_offset=size, exit_code=code,
                               activity="native-job_"+str(i)*32, output="native-output_"+str(i)*32)
                    body = json.dumps(job)
                    item.update(result=body, result_bytes=len(body), result_sha256=sha(body))
                    log["native_dispatch"]["jobs"].append(dict(coordinate=[i,j], activity=job["activity"],
                        command_sha256=sha(args[0]), events=trees[i]))
        for name, lines in (("tool-results", items), ("delay", delays)):
            (self.data/(name+".jsonl")).write_text("".join(json.dumps(r)+"\n" for r in lines))
        cap.update(actual_http=4, expected_http=4, bundle_sha256=self.bound["bundle_sha256"],
                   elf_sha256=self.candidate["elf_sha256"], launch_sha256=digest(self.data/"native-launch.json"),
                   outputs_sha256=digest(self.data/"gateway-outputs.json"),
                   time_limits=dict(batch_s=7200, session_s=None), model_timeout_ms=7200000,
                   script_sha256=self.plan["sha256"], delay_sha256=digest(self.data/"delay.jsonl"))
        store(self.data/"capture.json", cap)

    def control(self, key, spec):
        folder = self.root/key.replace("/", "-")
        folder.mkdir()
        store(folder/"native-launch.json", read(self.data/"native-launch.json"))
        token = sha(key)[:32]
        out = self.good[key]
        job = dict(state="completed", exit_code=0, stream="stdout+stderr", text=out, offset=0,
                   total_bytes=len(out), next_offset=len(out), version=1, truncated=False,
                   activity="native-job_"+token, output="native-output_"+token)
        store(folder/"observed.json", [dict(index=1, turn=0, call=0, tool="native_run", result=job)])
        args = spec["args"]
        tree = (trace([self.name], 0, "script", child=["echo", "done"], after=["echo", "status=0"])
                if key=="1/0" else trace(["inspect", self.name], 0, "inspect"))
        events = [dict(kind="tool-call", tool="native_run", input=1, message="one",
                       arguments=[["text", len(s.encode())] if isinstance(s, str) else ["u64"] for s in args]),
                  dict(kind="native-dispatch", activity=job["activity"], events=tree,
                       complete=True, command_sha256=sha(args[0])),
                  dict(kind="tool", tool="native_run", input=1, message="one", state="completed",
                       exit_code=0, success=True, truncated=False)]
        (folder/"observed.json.trace").write_text("".join(json.dumps(e)+"\n" for e in events))
        self.controls[key] = self.seal(folder, key)

    def seal(self, folder, role):
        sent = dict(initial=self.pack["initial"], layout=deepcopy(self.pack["layout"]),
                    bundle_sha256=digest(self.bundle/"bundle.json"), script_sha256=self.tape["script_sha256"],
                    path="/usr/bin:/bin")
        if role == "original":
            sent["plan_sha256"] = fingerprint(self.plan)
        elif role == "0/1":
            sent["path"] = "/native/bin:/usr/bin:/bin"
            sent["args"] = ["PATH=/native/bin:/usr/bin:/bin; inspect /app/demo", "/app", "once", 30, 60]
        else:
            sent["layout"]["files"][self.name] = 0o744
            sent["args"] = [self.commands[1], "/app", "once", 30, 60]
        files = (["capture.json", "logical-plans.json", "tool-results.jsonl", "delay.jsonl",
                  "gateway-outputs.json"] if role=="original" else ["observed.json", "observed.json.trace"])
        return folder, dict(role=role, binding_sha256=self.pin, input_sha256=fingerprint(sent),
                            agentos_sha=self.candidate["agentos_sha"], wagent_sha=self.candidate["wagent_sha"],
                            timed=False, run_id=role+"-run",
                            stages={f:digest(folder/f) for f in [*files, "native-launch.json"]})

    def review(self):
        return verify(self.bound, pin=self.pin, bundle=self.bundle,
                      original=self.seal(self.data, "original"), controls=self.controls)

    def test_separate_accounting(self):
        rows = read(self.data/"capture.json")["rows"]
        with self.assertRaises(CommandUnavailable):
            pages(self.data, rows, self.plan, True, records)
        result = self.review()
        self.assertEqual(result["state"], "expected-rejection-verified", result)
        self.assertEqual((result["executed"], result["rejected"], result["propagated"], result["unverified"]),
                         (8, 2, 1, 0))
        self.assertEqual([(e["status"],e["outer"]) for e in result["details"]], [(127,127),(126,0)])
        self.assertFalse(result["performance_eligible"])
        with self.assertRaises(CommandUnavailable):
            pages(self.data, rows, self.plan, True, records)

    def blocked(self):
        result = self.review()
        self.assertEqual(result["state"], "blocked", result)
        self.assertGreater(result["unverified"], 0)
        self.assertEqual((result["executed"], result["rejected"]), (0,0))

    def test_no_permission_or_historical_proof(self):
        self.pack["layout"]["files"][self.name] |= 0o100
        with self.assertRaises(ValueError):
            self.prepare()
        self.pack["layout"]["files"][self.name] = 0o644
        result = self.tape["rounds"][2]["tool_results"][1]
        old = result["output"]
        self.tape["rounds"][3]["tool_results"][1] = result
        for text in ("", old.split("Output:")[0], old.replace("126", "0"), old.replace("demo", "other"),
                     old.replace("Permission denied", "unavailable")):
            result["output"] = text
            with self.subTest(text=text), self.assertRaises(ValueError):
                self.prepare()

    def test_missing_or_conflicting_historical_echo(self):
        history = self.tape["rounds"][3]["tool_results"]
        item = history.pop(1)
        with self.assertRaises(ValueError):
            self.prepare()
        history.insert(1, dict(item, output=item["output"].replace("126", "0")))
        with self.assertRaises(ValueError):
            self.prepare()

    def test_no_rewriting_original_or_granting_extra_mode(self):
        for mode in (0o600, 0o700, 0o777):
            self.pack["layout"]["files"][self.name] = mode
            self.blocked()
        self.pack["layout"]["files"][self.name] = 0o644
        (self.blobs/self.pack["initial"][self.name]).write_text("exit 0")
        self.blocked()

    def test_rehashed_delivery_cannot_change_permissions(self):
        from cases import decode
        gateway = self.data/"gateway-outputs.json"
        event, = read(gateway)
        body = json.loads(decode(event["file"]["base64"]))
        body["entries"][1]["mode"] |= 0o100
        raw = json.dumps(body)
        self.file.update(sha256=sha(raw), bytes=len(raw))
        event["file"] = dict(self.file, base64=encode(raw.encode()))
        store(gateway, [event])
        path = self.data/"capture.json"
        cap = read(path)
        cap["outputs_sha256"] = digest(gateway)
        cap["rows"][0].update(file=self.file, answer_sha256=self.file["sha256"])
        store(path, cap)
        self.blocked()

    def test_whole_tree_after_first_rejection(self):
        path = self.data/"capture.json"
        old = read(path)
        for change in (
                lambda a,b: a.__delitem__(slice(1,3)),
                lambda a,b: b.__delitem__(slice(3,5)),
                lambda a,b: b[1].update(parent=2),
                lambda a,b: b[1].update(implemented=True),
                lambda a,b: b[1].update(resolution="not-found"),
                lambda a,b: b[1].update(argv_sha256="0"*64),
                lambda a,b: b[2].update(status=0),
                lambda a,b: b[3].update(tool="false"),
                lambda a,b: b[4].update(status=127),
                lambda a,b: b[3].update(interface="json"),
                lambda a,b: b[3].update(host_compute=True),
                lambda a,b: b[3].update(attempt=2),
                lambda a,b: b.extend(deepcopy(a)),
                lambda a,b: a[0].update(implemented=True)):
            raw = deepcopy(old)
            jobs = raw["rows"][0]["mechanisms"]["tool_audit"]["native_dispatch"]["jobs"]
            change(*(j["events"] for j in jobs[:2]))
            store(path, raw)
            with self.subTest(line=change.__code__.co_firstlineno):
                self.blocked()

    def test_no_substitution_or_mixing(self):
        original = deepcopy(self.controls)
        for changes in (dict(wagent_sha="c"*40), dict(agentos_sha="c"*40), dict(timed=True),
                        dict(binding_sha256="1"*64), dict(input_sha256="2"*64),
                        dict(run_id="original-run"), dict(role="original")):
            self.controls = deepcopy(original)
            self.controls["0/1"][1].update(changes)
            self.blocked()
        self.controls = original
        del self.controls["0/1"]
        self.blocked()

    def test_unsealed_plan_and_wrong_command(self):
        self.bound["jobs"]["1/0"]["rejection"]["outer"] = 126
        self.assertEqual(self.review()["state"], "blocked")
        self.bound["jobs"]["1/0"]["rejection"]["outer"] = 0
        bad = deepcopy(self.plan)
        bad["guest"][0][-1][1][0] = self.commands[0].replace("inspect", "true")
        store(self.data/"logical-plans.json", {"participant": bad})
        self.blocked()
        store(self.data/"logical-plans.json", {"participant": self.plan})
        path = self.data/"capture.json"
        old = read(path)
        for change in (dict(execution="linux"), dict(native_evidence_error=True),
                       dict(bundle_sha256=sha("other")), dict(script_sha256=sha("other")),
                       dict(toolbox_sha256={"tools": "disk"}), dict(model_timeout_ms=7200001)):
            store(path, dict(old, **change))
            self.blocked()

    def test_no_reuse_of_altered_control_inputs(self):
        for changes in (dict(path="/usr/bin:/bin"), dict(args=["other", "/app", "once", 30, 60]),
                        dict(initial={self.name: sha("different")})):
            folder, seal = self.controls["0/1"]
            sent = dict(initial=self.pack["initial"], layout=self.pack["layout"],
                        bundle_sha256=digest(self.bundle/"bundle.json"), script_sha256=self.tape["script_sha256"],
                        path="/native/bin:/usr/bin:/bin", args=self.bound["controls"]["0/1"]["args"])
            seal["input_sha256"] = fingerprint(dict(sent, **changes))
            self.blocked()
        self.controls["0/1"] = self.seal(folder, "0/1")
        folder, seal = self.controls["1/0"]
        layout = deepcopy(self.pack["layout"])
        layout["files"][self.name] = 0o755
        seal["input_sha256"] = fingerprint(dict(sent, layout=layout, path="/usr/bin:/bin",
                                                args=self.bound["controls"]["1/0"]["args"]))
        self.blocked()

    def test_no_hidden_control_or_second_start(self):
        path = self.data/"capture.json"
        old = read(path)
        for edit in (lambda log: log["native_dispatch"]["jobs"].append(log["native_dispatch"]["jobs"][0]),
                     lambda log: log["native_dispatch"]["jobs"][1].update(command_sha256=sha("other")),
                     lambda log: log["native_dispatch"]["jobs"][2]["events"].__delitem__(slice(4,6)),
                     lambda log: log["native_dispatch"]["jobs"][0].update(activity="native-job_"+"4"*32),
                     lambda log: log["inputs"][0][-2].update(state="timed_out"),
                     lambda log: log["inputs"][0][-2].update(success=False),
                     lambda log: log["inputs"][0][-3].update(tool="shell_run"),
                     lambda log: log["inputs"][0].extend(log["inputs"][0][-3:-1]),
                     lambda log: log.update(native_children=[{"coordinate":[0,1]}])):
            cap = deepcopy(old)
            edit(cap["rows"][0]["mechanisms"]["tool_audit"])
            store(path, cap)
            self.blocked()

    def test_positive_execution_and_output_required(self):
        key = "1/0"
        folder = self.controls[key][0]
        path = folder/"observed.json.trace"
        old = list(records(path))
        for edit in (lambda rows: rows[1].update(command_sha256=sha("other")),
                     lambda rows: rows.extend(deepcopy(rows)),
                     lambda rows: rows[1]["events"].__delitem__(slice(2,4)),
                     lambda rows: rows[1]["events"][1].update(implemented=False),
                     lambda rows: rows[1]["events"][1].update(argv_sha256=sha("other")),
                     lambda rows: rows[1]["events"][1].update(route="host"),
                     lambda rows: rows[1]["events"][3].update(status=126),
                     lambda rows: rows[1].update(complete=False),
                     lambda rows: rows[-1].update(exit_code=False)):
            items = deepcopy(old)
            edit(items)
            path.write_text("".join(json.dumps(r)+"\n" for r in items))
            self.controls[key] = self.seal(folder, key)
            self.blocked()
        path.write_text("".join(json.dumps(r)+"\n" for r in old))
        path = folder/"observed.json"
        result, = read(path)
        for changes in (dict(text="x"*len(self.good[key])), dict(state="failed"), dict(exit_code=1),
                        dict(activity="native-job_"+"0"*32, output="native-output_"+"0"*32)):
            store(path, [dict(result, result=dict(result["result"], **changes))])
            self.controls[key] = self.seal(folder, key)
            self.blocked()

    def test_control_never_authorizes_wider_permissions_or_other_image(self):
        folder = self.controls["1/0"][0]
        path = folder/"native-launch.json"
        boot = read(path)
        for update in (dict(elf_sha256="a"*64), dict(multiboot_sha256="a"*64), dict(kvm=False),
                       dict(argv=boot["argv"]+["-drive", "file=tools,id=tools"])):
            store(path, dict(boot, **update))
            self.controls["1/0"] = self.seal(folder, "1/0")
            self.blocked()
        store(path, boot)
        self.controls["1/0"] = self.seal(folder, "1/0")
        self.controls["1/0"][1]["input_sha256"] = self.bound["input_sha256"]
        self.blocked()
        self.controls["1/0"] = self.seal(folder, "1/0")
        store(self.data/"observed.json", read(folder/"observed.json"))
        self.blocked()

    def test_missing_page_or_forged_output(self):
        path = self.data/"tool-results.jsonl"
        rows = list(records(path))
        path.write_text("".join(json.dumps(r)+"\n" for r in rows[:-1]))
        self.blocked()
        for change in (dict(exit_code=False), dict(state="failed"), dict(text="x"*len(self.outputs[2])),
                       dict(truncated=True), dict(activity="native-job_"+"0"*32)):
            items = deepcopy(rows)
            item = items[-1]
            body = json.dumps(dict(json.loads(item["result"]), **change))
            item.update(result=body, result_bytes=len(body), result_sha256=sha(body))
            path.write_text("".join(json.dumps(r)+"\n" for r in items))
            self.blocked()
