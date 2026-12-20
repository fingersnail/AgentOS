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

    def test_missing_evidence_and_wrong_identity(self):
        self.assertEqual(self.review(sealed=False)["state"], "blocked")
        old = deepcopy(self.proof)
        for edit in (lambda p: p.update(observer_run="original-run"),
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
        self.long = "-rwxr--r-- 1 user user 11 Feb  1 10:30 /app/demo\n"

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
        proof = dict(activity="job", listing=dict(stat={"/app/demo": ["guest", "guest", "Feb  1 10:30"]}))
        new = self.long.replace("user", "guest")+"done\nstatus=0\n"
        env.classify(policy, "2/0", new.encode(), proof)
        with self.assertRaises(ValueError):
            env.classify(policy, "2/0", new.replace("done", "other").encode(), proof)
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
        rule = dict(module="sample", release="native", artifact=sha("artifact"),
                    calls=[dict(coordinate="2/0", api="array", args=sha("args"), result=sha("result"))])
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
        calls = rules["1/0"]["version"]["calls"]
        for extra in (calls[0], dict(calls[0], coordinate="0/1", api="skipped")):
            calls.append(extra)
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


class Differences(unittest.TestCase):
    def test_file_fields_and_diagnostic_are_separate(self):
        old = "-rw-r--r-- 1 bench bench 11 Feb  1 10:30 /app/x\n"
        new = "-rw-r--r-- 1 guest guest 11 Jan  1  1970 /app/x\n"
        rule = dict(directory="/app", stat={"/app/x": ["bench", "bench", "Feb  1 10:30"]})
        measured = dict(stat={"/app/x": ["guest", "guest", "Jan  1  1970"]})
        policy = dict(rules={"a": {"listing": rule}}, outputs={"a": old})
        proof = dict(activity="ticket", listing=measured)
        env.classify(policy, "a", new.encode(), proof)
        for before, after in (("-rw-r--r--", "-rwxr-xr-x"), (" 11 ", " 12 "), ("/app/x", "/app/y"),
                              (" 1 guest", " 2 guest"), ("guest", "invented")):
            with self.assertRaises(ValueError):
                env.classify(policy, "a", new.replace(before, after).encode(), proof)
        with self.assertRaises(ValueError):
            env.listing(old, rule, {"stat": {}})

    def test_directory_proof(self):
        prefix = ("total 4\ndrwxr-xr-x 3 owner owner 40 May  1 00:00 .\n"
                  "dr-xr-xr-x 5 owner owner 60 May  1 00:00 ..\n")
        old = (prefix+"dr-xr-xr-x 2 owner owner 40 May  1 00:00 .mount\n"
               "-rw-r--r-- 1 owner owner 7 May  1 00:00 input\n")
        directory = "/app/.mount"
        policy = {"initial": {"/app/input": sha("payload")}, "directories": ["/app"],
                  "jobs": ["0/1", "1/0"]}
        rule = dict(directory="/app", stat={}, absent=[directory],
                    mounts={directory: "auxiliary", "/app/input": sha("payload")})
        observed = dict(stat={}, mounts={"/app/input": sha("payload")}, reads={"1/0": ["/app/input"]})
        env.check_mounts(policy, "0/1", rule, observed)
        new = prefix+old.splitlines(True)[-1]
        policy.update(rules={"0/1": dict(listing=rule)}, outputs={"0/1": old})
        proof = dict(activity="ticket", listing=observed)
        env.classify(policy, "0/1", new.encode(), proof)
        for extra in (new.replace("total 4", "total 8"), new.replace("drwxr-xr-x 3", "dr-xr-xr-x 2"),
                      new.replace(" 60 ", " 64 "), prefix, new+"extra\n"):
            with self.assertRaises(ValueError):
                env.classify(policy, "0/1", extra.encode(), proof)
        for delta in (dict(mounts={}), dict(mounts=rule["mounts"]), dict(reads={}),
                      dict(reads={"1/0": ["/app"]}), dict(reads={"1/0": [directory+"/file"]})):
            with self.assertRaises(ValueError):
                env.check_mounts(policy, "0/1", rule, dict(observed, **delta))
        for path in (directory, directory+"/real"):
            with self.assertRaises(ValueError):
                env.check_mounts(dict(policy, directories=["/app", path]), "0/1", rule, observed)
        with self.assertRaises(ValueError):
            env.check_mounts(policy, "0/1", dict(rule, mounts=observed["mounts"]), observed)

    def test_real_version_and_used_api(self):
        ref = dict(module="sample", release="native-build", artifact=sha("build"),
                   calls=[dict(coordinate="2/0", api="array", args=sha("args"), result=sha("result"))])
        sources = {"0/0": "python3 -c 'import sample; print(sample.__version__)'",
                   "2/0": "python3 <<'PY'\nimport sample as s\ns.array([3])\nPY"}
        trees = {key: env.python_source(cmd) for key, cmd in sources.items()}
        env.api_scope(trees, "0/0", ref)
        with self.assertRaises(ValueError):
            env.api_scope({**trees, "3/0": env.python_source("python -c 'import sample; sample.sort()'")}, "0/0", ref)
        with self.assertRaises(ValueError):
            indirect = env.python_source("python -c 'import sample; f=getattr(sample, name)'")
            env.api_scope({**trees, "3/0": indirect}, "0/0", ref)
        proof = dict(ref, probe="native-build\n", status=0)
        self.assertEqual(env.version("1.2.3\n", ref, proof), "native-build\n")
        for altered in (dict(release="1.2.3"), dict(probe="pretend\n"), dict(artifact=sha("other")),
                        dict(status=1), dict(status=False), dict(calls=[]), dict(calls=ref["calls"]*2),
                        dict(calls=[dict(ref["calls"][0], result=sha("wrong"))])):
            with self.assertRaises(ValueError):
                env.version("1.2.3\n", ref, dict(proof, **altered))

    def test_multiset_preserves_duplicates_sections_and_effects(self):
        old = "one\na\nb\na\ntwo\nc\nd\n"
        new = "one\nb\na\na\ntwo\nd\nc\n"
        rule = dict(groups=[["one", 3, "left"], ["two", 2, "right"]],
                    effects={"0/1": sha("writes"), "1/0": sha("consumer")})
        proof = dict(effects=rule["effects"], emitted=[
            ["left", "set", [sha(x) for x in ("b\n", "a\n", "a\n")]],
            ["right", "set", [sha(x) for x in ("d\n", "c\n")]]])
        env.unordered(old, new, rule, proof)
        duplicate = deepcopy(proof)
        duplicate["emitted"][0][2][1] = sha("b\n")
        with self.assertRaises(ValueError):
            env.unordered(old, new.replace("a\n", "b\n", 1), rule, duplicate)
        for wrong in (new.replace("a\n", "b\n", 1), new.replace("a\n", "", 1),
                      "one\nb\nc\na\ntwo\nd\na\n", new.rstrip(), new+"d\n"):
            with self.assertRaises(ValueError):
                env.unordered(old, wrong, rule, proof)
        for edit in (lambda p: p["effects"].update({"1/0": sha("changed")}),
                     lambda p: p["effects"].clear(), lambda p: p["emitted"][0].__setitem__(1, "list")):
            altered = deepcopy(proof)
            edit(altered)
            with self.assertRaises(ValueError):
                env.unordered(old, new, rule, altered)
