"""Synthetic mutations. No guest, workload, external checker or controller."""
from copy import deepcopy
from hashlib import sha256
import json
import unittest

import environment_review as env
from evidence import read, records
from registration import fingerprint
import test_rejections as fixture


def sha(value):
    return sha256(value.encode()).hexdigest()


class Independent(unittest.TestCase):
    """A nested permission failure with a real outer success and a later script."""

    def setUp(self):
        f = fixture.Rejections()
        f.setUp()
        self.addCleanup(f.doCleanups)
        self.f = f
        self.rules = {"1/0": {"line": {"prefix": "{\n", "suffix": "\n}"}}}
        self.observer = sha("independent instrument and reference plan")
        self.bound = env.bind(f.bound, pin=f.pin, bundle=f.bundle, rules=self.rules, observer_sha256=self.observer)
        self.pin = fingerprint(self.bound)
        self.proof = {"environment_sha256": self.pin, "observer_sha256": self.observer, "original_run": "original-run",
                      "timed": False,
                      "observer_run": "observer", "candidate": f.candidate, "input_sha256": f.bound["input_sha256"],
                      "observations": {"0:1/0": {"activity": "native-job_"+"1"*32,
                                                 "line": {"source": "{\n"+f.commands[1]+"\n}", "offset": 2}}}}
        self.path = f.data/"tool-results.jsonl"
        self.items = list(records(self.path))
        self.output = f.outputs[1].replace("line 1:", "line 2:")
        self.put(self.output)

    def put(self, output):
        items = deepcopy(self.items)
        row = items[2]
        job = json.loads(row["result"])
        size = len(output.encode())
        job.update(text=output, next_offset=size, total_bytes=size)
        body = json.dumps(job)
        row.update(result=body, result_sha256=sha(body), result_bytes=len(body))
        self.path.write_text("".join(json.dumps(r)+"\n" for r in items))

    def review(self, *, sealed=True):
        f = self.f
        root, seal = f.seal(f.data, "original")
        if sealed:
            seal["environment_sha256"] = self.pin
        return env.audit(f.bound, pin=f.pin, bundle=f.bundle, controls=f.controls, original=(root, seal),
                         policy=self.bound, policy_pin=self.pin, measurements=self.proof,
                         measurement_pin=fingerprint(self.proof))

    def test_conditional_preserves_original_rejections(self):
        report = self.review()
        self.assertEqual(report["state"], "conditional", report)
        self.assertEqual(report["strict"], "CommandUnavailable")
        self.assertEqual(report["history"], self.f.review())
        self.assertEqual(report["history"]["state"], "blocked")
        self.assertEqual(report["history"]["executed"], 0)
        self.assertEqual(report["history"]["rejected"], 0)
        self.assertEqual(report["classified"][0]["kinds"], ["line"])
        self.assertFalse(report["performance_eligible"])

    def test_unplanned_or_forged_output(self):
        for output in (self.output.replace("2:", "3:"), self.output.replace("126", "0"),
                       self.output+"extra\n", self.output.replace("demo", "other")):
            self.put(output)
            self.assertEqual(self.review()["state"], "blocked")

    def test_virtual_source_and_independent_displacement(self):
        f = self.f
        cmd = f.commands[1]
        rule = dict(kind="virtual", entry="Script::bash_group", first=4,
                    bridge=sha("bridge"), parser=sha("parser"), command_sha256=sha(cmd))
        self.rules["1/0"]["line"] = rule
        self.bound = env.bind(f.bound, pin=f.pin, bundle=f.bundle, rules=self.rules, observer_sha256=self.observer)
        self.pin = self.proof["environment_sha256"] = fingerprint(self.bound)
        self.put(f.outputs[1].replace("line 1:", "line 4:"))
        trace = dict(elf_sha256=f.candidate["elf_sha256"], bridge=rule["bridge"], parser=rule["parser"], probes=[])
        self.proof["observations"]["0:1/0"]["line"] = trace
        for entry, first in (("Script::new", 1), (rule["entry"], 4)):
            for shift in (0, 1):
                line = first+shift
                trace["probes"].append(dict(entry=entry, source="\n"*shift+cmd, offset=0, first=first,
                    line=line, activity=f"probe-{entry}-{shift}", status=0,
                    tree_sha256=fingerprint(f.bound["jobs"]["1/0"]["events"]),
                    output_sha256=sha(f.outputs[1].replace("line 1:", f"line {line}:"))))
        report = self.review()
        self.assertEqual(report["state"], "conditional", report)
        self.assertEqual(report["history"]["state"], "blocked")
        good = deepcopy(self.proof)
        for edit in (lambda t: t.update(bridge=sha("wrong")), lambda t: t.update(parser=sha("wrong")),
                     lambda t: t.update(elf_sha256=sha("other")), lambda t: t["probes"].pop(),
                     lambda t: t["probes"][0].update(first=True),
                     lambda t: t["probes"][1].update(entry=rule["entry"]),
                     lambda t: t["probes"][2].update(source="{\n"+cmd+"\n}"),
                     lambda t: t["probes"][2].update(source=cmd+" "),
                     lambda t: t["probes"][2].update(offset=2),
                     lambda t: t["probes"][2].update(status=126),
                     lambda t: t["probes"][2].update(tree_sha256=sha("different")),
                     lambda t: t["probes"][3].update(line=4),
                     lambda t: t["probes"][3].update(output_sha256=sha("wrong continuation")),
                     lambda t: t["probes"][3].update(activity=t["probes"][0]["activity"]),
                     lambda t: t["probes"][3].update(activity="native-job_"+"1"*32)):
            self.proof = deepcopy(good)
            edit(self.proof["observations"]["0:1/0"]["line"])
            self.assertEqual(self.review()["state"], "blocked")
        self.proof = good
        self.put(self.output)
        self.assertEqual(self.review()["state"], "blocked")
        self.put(f.outputs[1].replace("line 1:", "line 4:")*2)
        self.assertEqual(self.review()["state"], "blocked")
        rule["command_sha256"] = sha("not original")
        with self.assertRaises(ValueError):
            env.bind(f.bound, pin=f.pin, bundle=f.bundle, rules=self.rules, observer_sha256=self.observer)

    def test_missing_evidence_and_wrong_identity(self):
        self.assertEqual(self.review(sealed=False)["state"], "blocked")
        old = deepcopy(self.proof)
        for edit in (lambda p: p.update(observer_run="original-run"),
                     lambda p: p.update(timed=True),
                     lambda p: p.update(observer_sha256=sha("other")),
                     lambda p: p.update(retries=1),
                     lambda p: p["observations"]["0:1/0"]["line"].update(status=1),
                     lambda p: p.update(input_sha256=sha("other")),
                     lambda p: p.update(observations={}),
                     lambda p: p["candidate"].update(elf_sha256=sha("wrong")),
                     lambda p: p["observations"]["0:1/0"].update(activity="other"),
                     lambda p: p["observations"]["0:1/0"]["line"].update(offset=1)):
            self.proof = deepcopy(old)
            edit(self.proof)
            self.assertEqual(self.review()["state"], "blocked")
        self.proof = old
        self.bound["rules"]["1/0"]["line"]["prefix"] = "{\n\n"
        self.assertEqual(self.review()["state"], "blocked")

    def test_no_generic_or_unrelated_exception(self):
        for rules in ({"1/0": {"skip": True}}, {"1/0": {"listing": {}}}, {"9/0": self.rules["1/0"]}):
            with self.assertRaises(ValueError):
                env.bind(self.f.bound, pin=self.f.pin, bundle=self.f.bundle, rules=rules, observer_sha256=self.observer)

    def test_extra_failure_or_missing_positive(self):
        arm = self.f.controls.pop("0/1")
        self.assertEqual(self.review()["state"], "blocked")
        self.f.controls["0/1"] = arm
        path = self.f.data/"capture.json"
        cap = read(path)
        log = cap["rows"][0]["mechanisms"]["tool_audit"]
        log["native_dispatch"]["jobs"][-1]["events"][-2]["status"] = 127
        fixture.store(path, cap)
        self.assertEqual(self.review()["state"], "blocked")


class CommandLists(unittest.TestCase):
    """Bind from the sealed source and the complete job tree, without running it."""

    def setUp(self):
        self.f = fixture.Rejections()
        self.f.setUp()
        self.addCleanup(self.f.doCleanups)
        self.listing = dict(directory="/app", stat={"/app/demo": ["user", "user", "Feb  1 10:30"]})
        size = (self.f.blobs/self.f.pack["initial"][self.f.name]).stat().st_size
        self.long = f"-rwxr-xr-x 1 user user {size} Feb  1 10:30 /app/demo\n"

    def replace(self, i, cmd, output):
        f = self.f
        f.tape["rounds"][i]["operations"][0]["arguments"]["cmd"] = cmd
        if cmd.startswith("chmod +x "):
            f.tape["artifacts"][f.name]["mode"] = 0o755
        f.plan["guest"][i][-1][1][0] = cmd
        for turn in f.tape["rounds"][i+1:]:
            turn["tool_results"][i]["output"] = f"Process exited with code {0 if i else 127}\nOutput:\n"+output

    def bind(self, bound, rules):
        return env.bind(bound, pin=fingerprint(bound), bundle=self.f.bundle, rules=rules,
                        observer_sha256=sha("observer"))

    def test_listing_after_mode_change_before_nested_script(self):
        cmd = 'chmod +x /app/demo && ls -l /app/demo && /app/demo; echo "status=$?"'
        self.replace(2, cmd, self.long+"done\nstatus=0\n")
        bound = self.f.prepare()
        rules = {"2/0": dict(listing=self.listing)}
        policy = self.bind(bound, rules)
        scope = policy["listings"]["2/0"]
        proof = dict(activity="job", listing=dict(activity="stat", files=scope["files"], argv_sha256=scope["argv"],
                                                stat={"/app/demo": ["guest", "guest", "Feb  1 10:30"]}))
        new = self.long.replace("user", "guest")+"done\nstatus=0\n"
        env.classify(policy, "2/0", new.encode(), proof)
        with self.assertRaises(ValueError):
            env.classify(policy, "2/0", new.replace("done", "other").encode(), proof)
        for field in ("stat", "files"):
            altered = deepcopy(proof)
            altered["listing"][field].clear()
            with self.assertRaises(ValueError):
                env.classify(policy, "2/0", new.encode(), altered)
        with self.assertRaises(ValueError):
            env.classify(policy, "2/0", new.replace("r-x", "rwx").encode(), proof)
        for mutation in (lambda e: e[3].update(argv_sha256=sha("another ls")),
                         lambda e: e[6].update(parent=0), lambda e: e.pop(6),
                         lambda e: e.insert(-1, e[3])):
            altered = deepcopy(bound)
            mutation(altered["jobs"]["2/0"]["events"])
            with self.assertRaises(ValueError):
                self.bind(altered, rules)

    def test_listing_must_be_executed_and_unambiguous(self):
        self.replace(0, "inspect /app/demo && ls -la /app", self.f.outputs[0])
        with self.assertRaises(ValueError):
            self.bind(self.f.prepare(), {"0/1": dict(listing=self.listing)})
        self.replace(2, "chmod +x /app/demo && ls -l /app/demo && ls -l /app/demo", self.long*2)
        with self.assertRaises(ValueError):
            self.bind(self.f.prepare(), {"2/0": dict(listing=self.listing)})
        self.replace(2, "chmod +x /app/demo && ls -n /app/demo", self.long)
        with self.assertRaisesRegex(ValueError, "unsupported listing form"):
            self.bind(self.f.prepare(), {"2/0": dict(listing=self.listing)})

    def version_case(self):
        self.replace(0, "ls -la /app && inspect /app/demo && python3 -c 'import sample; sample.skipped()'",
                     self.f.outputs[0])
        self.replace(1, "python3 -c 'import sample; print(sample.__version__)'", "1.0\n")
        self.f.good.pop("1/0")
        self.replace(2, "chmod +x /app/demo && python3 -c 'import sample as s; s.array([1])'", "")
        rule = version_rule()
        return self.f.prepare(), {"1/0": dict(version=rule)}

    def test_only_proved_short_circuit_skips_python(self):
        bound, rules = self.version_case()
        self.assertEqual(self.bind(bound, rules)["rules"], rules)
        for mutation in (lambda j: j.update(rejection=None),
                         lambda j: j["events"][4].update(status=0),
                         lambda j: j["events"][3].update(implemented=True),
                         lambda j: j["events"][3].pop("resolution"),
                         lambda j: j["events"][3].update(tool="unknown"),
                         lambda j: j["events"].pop(4)):
            altered = deepcopy(bound)
            mutation(altered["jobs"]["0/1"])
            with self.assertRaises(ValueError):
                self.bind(altered, rules)
        calls = rules["1/0"]["version"]["calls"]["events"]
        for extra in (dict(calls[0], ordinal=1), dict(calls[0], ordinal=1, coordinate="0/1", api="skipped")):
            calls.append(extra)
            rules["1/0"]["version"]["calls"]["count"] = len(calls)
            with self.assertRaises(ValueError):
                self.bind(bound, rules)
            calls.pop()

    def test_executed_python_cannot_disappear(self):
        _, rules = self.version_case()
        for suffix in ("python3 -c 'import sample; sample.unknown()'", "python3 script.py",
                       "python3 && cat <<'PY'\nimport sample; sample.array([1])\nPY",
                       "python3 -c 'import sample; sample.array([1])' && python3 -c 'print(2)'"):
            self.replace(2, "chmod +x /app/demo && "+suffix, "")
            with self.assertRaises(ValueError):
                self.bind(self.f.prepare(), rules)


def stream(events):
    return dict(count=len(events), truncated=False, events=events)


def version_rule():
    array = dict(type="ndarray", shape=[1], dtype="<i8", sha256=sha("raw"))
    values = dict(type="list", items=[dict(type="int", sha256=sha("one"))])
    call = dict(ordinal=0, coordinate="2/0", site=[1, 20], api="array", receiver=None,
                args=[values], kwargs={}, outcome="return", value=array)
    return dict(module="sample", release="native", artifact=sha("artifact"), reference_release="1.0",
                reference_artifact=sha("fixed installation"), reference_run="fixed", calls=stream([call]))


def policy_for(key):
    jobs = [key, "3/0"]
    scope = {k: dict(call=sha("call"+k), tree=sha("tree"+k)) for k in jobs}
    return dict(jobs=jobs, scope=scope, delivery=sha("delivered"))


def effects(policy, directory=False):
    facts = {}
    for i, (k, scope) in enumerate(policy["scope"].items()):
        access = [dict(path="/app", op="enumerate", status=0)] if directory and not i else []
        facts[k] = dict(call_sha256=scope["call"], tree_sha256=scope["tree"],
                        control_sha256=sha("control"), consumed_sha256=sha("uses"), writes_sha256=sha("writes"),
                        delivery_sha256=policy["delivery"], display_consumed=False, accesses=stream(access))
    return facts


def pins(facts):
    return {k: fingerprint(v) for k, v in facts.items()}


class Directory(unittest.TestCase):
    def setUp(self):
        self.key = "0/0"
        self.policy = p = policy_for(self.key)
        p.update(initial={"/app/in": sha("data")}, directories={"/app": 0o755})
        files = {"/app/in": dict(mode=0o644, size=4, sha256=sha("data"))}
        p["listings"] = {self.key: dict(target="/app", files=files, inventory=files, argv=sha("ls"))}
        self.old = ("total 4\n"
                    "drwxr-xr-x    3 owner group    120 Feb  1 10:30 .\n"
                    "drwxrwsr-x   12 owner group    456 Feb  1 10:30 ..\n"
                    "dr-xr-xr-x    2 owner group     40 Feb  1 10:30 aux\n"
                    "-rw-r--r--    1 owner group      4 Feb  1 10:30 in\n")
        self.new = ("total 9\n"
                    "drwxr-xr-x    1 guest guest   4096 Jan  1  1970 .\n"
                    "drwxr-xr-x    1 guest guest   4096 Jan  1  1970 ..\n"
                    "-rw-r--r--    1 guest guest      4 Jan  1  1970 in\n")

        def snapshot(original):
            mounts = {"/app": 0o755, **files}
            if original:
                mounts["/app/aux"] = 0o555
            data = ({"/app": (0o755, 3, 120, 0), "/": (0o2775, 12, 456, 0),
                     "/app/aux": (0o555, 2, 40, 0), "/app/in": (0o644, 1, 4, 8)} if original else
                    {"/app": (0o755, 1, 4096, 8), "/": (0o755, 1, 4096, 8), "/app/in": (0o644, 1, 4, 2)})
            labels = (["owner", "group", "Feb  1 10:30"] if original else ["guest", "guest", "Jan  1  1970"])
            entries = {k: dict(mode=m, links=l, size=s, blocks=b, owner=labels[0], group=labels[1], time=labels[2],
                               uid=21, gid=42)
                       for k, (m, l, s, b) in data.items()}
            return dict(mounts=mounts, enumeration=list(entries), entries=entries, block_unit=512, total_unit=1024,
                        source_sha256=sha("historical" if original else "native"))
        identity = dict(uid=21, gid=42, groups=[], umask=0o022, acl=False,
                        capabilities=[], access=7, file_gid=42, dir_gid=42, file_mode=0o644, dir_mode=0o2755)
        facts = effects(p, True)
        self.rule = dict(directory="/app", absent=["/app/aux"], mounts={**p["initial"], "/app/aux": "auxiliary"},
                         stat={k: ["owner", "group", "Feb  1 10:30"] for k in ("/app", "/", "/app/in")},
                         reference=snapshot(True), parent=dict(before=0o2775, after=0o755),
                         accounting=dict(source_sha256=sha("native"), block_unit=512, total_unit=1024),
                         identity=identity, effects=pins(facts))
        self.proof = dict(activity="ls-observer", argv_sha256=sha("ls"), files=files, snapshot=snapshot(False),
                          stat={k: ["guest", "guest", "Jan  1  1970"] for k in self.rule["stat"]},
                          identity=dict(identity, dir_mode=0o755), effects=facts)
        p.update(outputs={self.key: self.old}, rules={self.key: {"listing": self.rule}})

    def review(self, proof, text=None):
        env.classify(self.policy, self.key, (text or self.new).encode(), dict(activity="original", listing=proof))

    def test_recompute_directory_and_identity(self):
        self.review(self.proof)
        for old, new in (("total 9", "total 8"), ("4096", "140"), (" 1 guest", " 5 guest"),
                         ("drwxr-xr-x", "drwxrwxrwx"), ("in\n", "changed\n"), ("guest", "fake")):
            with self.assertRaises(ValueError):
                self.review(self.proof, self.new.replace(old, new))
        for edit in (lambda p: p["stat"].pop("/app/in"), lambda p: p.update(argv_sha256=sha("other")),
                     lambda p: p["files"]["/app/in"].update(sha256=sha("other")),
                     lambda p: p["snapshot"]["mounts"].pop("/app/in"),
                     lambda p: p["snapshot"]["enumeration"].pop(),
                     lambda p: p["snapshot"]["enumeration"].append("/app"),
                     lambda p: p["snapshot"]["entries"]["/app"].update(mode=0o777),
                     lambda p: p["snapshot"]["entries"]["/"].update(uid=22),
                     lambda p: p["snapshot"].update(source_sha256=sha("fake mount")),
                     lambda p: p["snapshot"]["entries"]["/app/in"].update(size=6),
                     lambda p: p["snapshot"].update(block_unit=0), lambda p: p["snapshot"].update(total_unit=512),
                     lambda p: p["identity"].update(access=5), lambda p: p["identity"].update(groups=[False]),
                     lambda p: p["identity"].update(file_gid=91), lambda p: p["identity"].update(acl=True),
                     lambda p: p["identity"].update(uid=0), lambda p: p["identity"].update(capabilities=["override"]),
                     lambda p: p["effects"].pop("3/0")):
            altered = deepcopy(self.proof)
            edit(altered)
            with self.assertRaises((ValueError, KeyError)):
                self.review(altered)

    def test_even_predeclared_extra_rights_or_dependencies_block(self):
        for path, op in (("/app/aux/real", "stat"), ("/app", "enumerate"), ("/", "stat"), ("/new", "create")):
            altered = deepcopy(self.proof)
            altered["effects"]["3/0"]["accesses"] = stream([dict(path=path, op=op, status=1)])
            self.rule["effects"] = pins(altered["effects"])
            with self.assertRaises(ValueError):
                self.review(altered)
        self.rule["effects"] = pins(self.proof["effects"])
        self.rule["parent"]["after"] = 0o777
        self.proof["snapshot"]["entries"]["/"]["mode"] = 0o777
        with self.assertRaisesRegex(ValueError, "parent permissions"):
            self.review(self.proof, self.new.replace("drwxr-xr-x    1 guest guest   4096 Jan  1  1970 ..",
                                                   "drwxrwxrwx    1 guest guest   4096 Jan  1  1970 .."))

    def test_exclusions_never_cover_real_input(self):
        self.policy["directories"]["/app/aux/real"] = 0o700
        with self.assertRaisesRegex(ValueError, "task input"):
            self.review(self.proof)


class PythonFacts(unittest.TestCase):
    def test_receiver_exception_and_reference_closure(self):
        rule = version_rule()
        trees = {"1/0": env.python_source("python -c 'import sample; print(sample.__version__)'"),
                 "2/0": env.python_source("python -c 'import sample as s; x=s.array([1]); x.sum()'")}
        array = rule["calls"]["events"][0]
        array["site"] = [1, 22]
        total = dict(ordinal=1, coordinate="2/0", api="sum", site=[1, 36], receiver=array["value"],
                     args=[], kwargs={}, outcome="raise", value={"type":"exception", "class":"ValueError",
                                                                  "sha256":sha("out of range")})
        rule["calls"] = stream([array, total])
        env.api_scope(trees, "1/0", rule)
        for edit in (lambda r: r.update(truncated=True), lambda r: r.update(count=1),
                     lambda r: r["events"][1].update(api="unknown"),
                     lambda r: r["events"][1].update(site=[1, 37]),
                     lambda r: r["events"][1].update(outcome="return"),
                     lambda r: r["events"].reverse()):
            altered = deepcopy(rule)
            edit(altered["calls"])
            with self.assertRaises(ValueError):
                env.api_scope(trees, "1/0", altered)

    def test_real_version_and_used_api(self):
        key = "1/0"
        policy = policy_for(key)
        policy["scope"]["2/0"] = dict(call=sha("api"), tree=sha("script"))
        trees = {key: env.python_source("python -c 'import sample; print(sample.__version__)'"),
                 "2/0": env.python_source("python3 -c 'import sample as s; s.array([1])'")}
        rule = version_rule()
        env.api_scope(trees, key, rule)
        loads = {k: dict(activity="load"+k, module="sample", artifact=rule["artifact"], release="native",
                         call_sha256=v["call"], tree_sha256=v["tree"]) for k, v in policy["scope"].items()
                 if k != "3/0"}
        proof = dict(probe="native\n", status=0, loads=loads,
                     calls=stream([dict(activity="load2/0", call=rule["calls"]["events"][0])]))
        self.assertEqual(env.version("1.0\n", rule, proof, policy, key, set()), "native\n")
        for edit in (lambda p: p.update(probe="fake\n"), lambda p: p.update(status=False),
                     lambda p: p["loads"].pop("2/0"), lambda p: p["loads"]["2/0"].update(artifact=sha("other")),
                     lambda p: p["loads"]["2/0"].update(module="other"),
                     lambda p: p.update(calls=stream([])), lambda p: p["calls"].update(truncated=True),
                     lambda p: p["calls"]["events"][0].update(activity="wrong")):
            altered = deepcopy(proof)
            edit(altered)
            with self.assertRaises(ValueError):
                env.version("1.0\n", rule, altered, policy, key, set())
        for edit in (lambda c: c["value"].update(dtype="<u8"), lambda c: c["value"].update(shape=[True]),
                     lambda c: c["value"].update(sha256=sha("other")), lambda c: c.update(ordinal=1),
                     lambda c: c.update(outcome="raise"), lambda c: c.update(args=[])):
            altered = deepcopy(proof)
            edit(altered["calls"]["events"][0]["call"])
            with self.assertRaises(ValueError):
                env.version("1.0\n", rule, altered, policy, key, set())
        for src in ("import sample; sample.sort()", "import sample; f=getattr(sample, name)",
                    "import sample; x=sample.array([1]); x.sum()"):
            with self.assertRaises(ValueError):
                env.api_scope({**trees, "3/0": env.python_source(f"python -c '{src}'")}, key, rule)

    def test_internal_iteration_and_downstream_effects(self):
        key = "0/1"
        policy = policy_for(key)
        tree = env.python_source("python3 <<'PY'\nleft={1,2,3}\nfor x in left: print(x)\nPY")
        old, new = "one\na\nb\na\n", "one\nb\na\na\n"
        facts = effects(policy)
        rule = dict(groups=[["one", 3, "left"]], effects=pins(facts))
        origins = env.iteration_sources(tree, rule["groups"])
        policy.update(origins={key: origins})
        visits = [dict(member=fingerprint(i), lines=[sha(line)]) for i, line in zip((2, 1, 3), ("b\n","a\n","a\n"))]
        event = dict(name="left", type="set", definition=[1, 5], loop=[2, 0], object="id", iterated="id",
                     visits=stream(visits))
        proof = dict(activity="iteration", call_sha256=sha("call"+key), tree_sha256=sha("tree"+key),
                     effects=facts, iterations=stream([event]))
        env.unordered(old, new, rule, proof, policy, key)
        for edit in (lambda e: e.update(type="list"), lambda e: e.update(iterated="other"),
                     lambda e: e.update(definition=[1, 4]), lambda e: e.update(loop=[2, 1]),
                     lambda e: e["visits"].update(truncated=True),
                     lambda e: e["visits"]["events"][1].update(member=fingerprint(2)),
                     lambda e: e["visits"]["events"].pop()):
            altered = deepcopy(proof)
            edit(altered["iterations"]["events"][0])
            with self.assertRaises(ValueError):
                env.unordered(old, new, rule, altered, policy, key)
        for edit in (dict(writes_sha256=sha("changed")), dict(control_sha256=sha("branch")),
                     dict(delivery_sha256=sha("else")), dict(display_consumed=True)):
            altered = deepcopy(proof)
            altered["effects"]["3/0"].update(edit)
            with self.assertRaises(ValueError):
                env.unordered(old, new, rule, altered, policy, key)
        visits[1]["lines"] = [sha("b\n")]
        with self.assertRaises(ValueError):
            env.unordered(old, new.replace("a\n", "b\n", 1), rule, proof, policy, key)

    def test_group_iteration_must_use_bound_set(self):
        source = ("python3 <<'PY'\nleft={1,2}\nright={3,4}\n"
                  "def rows(data):\n vals=data\n for v in vals: yield v\n"
                  "for title, items in [('L',left),('R',right)]:\n print(title)\n"
                  " for v in rows(items): print(v)\nPY")
        groups = [["L", 2, "left"], ["R", 2, "right"]]
        self.assertEqual(set(env.iteration_sources(env.python_source(source), groups)), {"left", "right"})
        for before, after in (("vals=data", "vals=data\n vals=[]"), ("rows(items)", "rows(right)"),
                              ("'L',left", "'L',right"), ("in vals:", "in sorted(vals):")):
            with self.assertRaises(ValueError):
                env.iteration_sources(env.python_source(source.replace(before, after)), groups)
