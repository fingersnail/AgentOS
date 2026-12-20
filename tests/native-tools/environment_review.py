"""Offline classification of independently measured environment differences.

Only an already checked rejection tree with exact controls is eligible. Keep
the original outcomes separate, including every mismatching byte digest.
"""
import ast
from collections import Counter
from copy import deepcopy
from hashlib import sha256
from pathlib import Path, PurePosixPath
import re

from cases import require
from evidence import read, records
import expected_rejections
import receipts
from registration import fingerprint
from rejection_plan import checked_sha, commands, compile_job, history, observation, sealed_bundle


def sha(text):
    return sha256(text.encode()).hexdigest()


def absolute(path):
    p = PurePosixPath(path)
    require(p.root == "/" and ".." not in p.parts and str(p) == path and "\0" not in path,
            "ambiguous filesystem path")
    return p


def check_mounts(policy, key, rule, evidence):
    """Only omitted auxiliary directories may disappear from the mounted inventory."""
    directory = absolute(rule["directory"])
    missing = {absolute(name) for name in rule["absent"]}
    require(missing and len(missing) == len(rule["absent"]), "missing or repeated exclusion")
    initial = policy["initial"]
    before = rule["mounts"]
    for name, value in before.items():
        absolute(name)
        if value != "auxiliary":
            checked_sha(value)
    require(all(before.get(p) == h for p, h in initial.items()), "incomplete sealed inventory")
    for path in missing:
        require(path != directory and path.parent == directory and before.get(str(path)) == "auxiliary"
                and not any(absolute(p).is_relative_to(path) for p in [*initial, *policy["directories"]]),
                "exclusion touches a task input")
    require(evidence["mounts"] == {p: h for p, h in before.items() if absolute(p) not in missing},
            "mounted inventory changed")
    later = policy["jobs"][policy["jobs"].index(key)+1:]
    require(evidence["reads"].keys() == set(later), "missing dependency observations")
    for reads in evidence["reads"].values():
        require(isinstance(reads, list), "unresolved dependency")
        for name in reads:
            p = absolute(name)
            require(not any(p.is_relative_to(d) or d.is_relative_to(p) for d in missing),
                    "downstream dependency on omitted directory")


# Keep every byte outside the three captured fields (including padding).
LONG = re.compile(r"(?P<mode>[-d][rwxstST-]{9}) +[0-9]+ +(?P<owner>[^\s/]+) +(?P<group>[^\s/]+)"
                  r" +[0-9]+ +(?P<time>[A-Z][a-z]{2} [ 0-3][0-9] (?:[0-2][0-9]:[0-5][0-9]| [0-9]{4}))"
                  r" (?P<name>.+)\n")


def listing(old, rule, measured):
    directory = absolute(rule["directory"])
    extra = {"mounts", "reads"} if "absent" in rule else set()
    require(set(measured) == {"stat"} | extra, "unexpected listing evidence")
    require(rule["stat"].keys() == measured["stat"].keys(), "incomplete stat measurements")
    absent = set(rule.get("absent", []))
    require(not absent.intersection(rule["stat"]), "conflicting stat and mount evidence")
    seen = set()
    result = []
    in_listing = True
    for index, line in enumerate(old.splitlines(True)):
        match = LONG.fullmatch(line)
        if not match:
            if index or not re.fullmatch(r"total [0-9]+\n", line):
                in_listing = False
            result.append(line)
            continue
        name = match["name"]
        require("/" not in name or name.startswith("/"), "unknown listing root")
        path = str(directory/name)
        if name in (".", ".."):
            path = str(directory if name == "." else directory.parent)
        else:
            absolute(path)
        if path not in absent and path not in rule["stat"]:
            result.append(line)
            continue
        require(in_listing and path not in seen, "ambiguous listing entry")
        seen.add(path)
        if path in absent:
            require(match["mode"].startswith("d"), "omitted entry is not a directory")
            continue
        fields = ("owner", "group", "time")
        require([match[f] for f in fields] == rule["stat"][path], "stat reference differs from recording")
        values = measured["stat"][path]
        require(isinstance(values, list) and len(values) == 3, "invalid stat evidence")
        for field, value in reversed(list(zip(fields, values, strict=True))):
            line = line[:match.start(field)] + value + line[match.end(field):]
        changed = LONG.fullmatch(line)
        require(changed and changed["name"] == name and [changed[f] for f in fields] == values,
                "stat field affecting another column")
        result.append(line)
    require(seen == absent.union(rule["stat"]), "listing lacks a bound entry")
    return "".join(result)


def diagnostic(old, cmd, rule, trace):
    prefix = rule["prefix"]
    require(re.fullmatch(r"\{\n+", prefix) and rule["suffix"] == "\n}" and "\n" not in cmd,
            "unsupported grouping")
    require(set(trace) == {"source", "offset"} and trace["source"] == prefix+cmd+rule["suffix"]
            and type(trace["offset"]) is int
            and trace["offset"] == len(prefix.encode()), "unproven source map")
    diagnostic_line = re.compile(r"^((?:/[\w./-]+|bash|sh): line )1(: .+: (?:Permission denied|command not found))$", re.M)
    text, n = diagnostic_line.subn(lambda m: m[1]+str(1+prefix.count("\n"))+m[2], old)
    require(n == 1, "ambiguous diagnostic")
    return text


def python_source(cmd, words=None):
    if words is None:
        calls = list(commands(cmd))
        require(len(calls) == 1, "a command list needs a bound Python entry")
        words, _ = calls[0]
    require(PurePosixPath(words[0]).name in ("python", "python3"), "not a Python command")
    if len(words) == 3 and words[1] == "-c":
        return ast.parse(words[2])
    require(len(words) == 1 and "<<" in cmd, "missing literal Python source")
    return ast.parse(cmd.strip().partition("\n")[2].rsplit("\n", 1)[0])


def version(old, rule, measured):
    require(set(measured) == {"module", "artifact", "release", "calls", "probe", "status"}
            and type(measured["status"]) is int and measured["status"] == 0
            and re.fullmatch(r"[\w.+-]+\n", old) and re.fullmatch(r"[\w.+-]+", rule["release"])
            and rule["calls"] and measured["probe"] == rule["release"]+"\n",
            "invalid independent version probe")
    checked_sha(rule["artifact"])
    require(all(measured[k] == rule[k] for k in ("module", "release", "artifact", "calls")),
            "module implementation or API results differ")
    for call in rule["calls"]:
        require(set(call) == {"coordinate", "api", "args", "result"}, "unexpected API evidence")
        checked_sha(call["args"])
        checked_sha(call["result"])
    return measured["probe"]


def api_scope(trees, key, rule):
    """The version print alone supplies no evidence for the APIs being used."""
    module = rule["module"]
    require(module.isidentifier(), "invalid module")
    expected = ast.parse(f"import {module}; print({module}.__version__)")
    require(key in trees and ast.dump(trees[key]) == ast.dump(expected), "not a pure version query")
    required = Counter()
    for coord, tree in trees.items():
        if coord == key:
            continue
        aliases = set()
        for node in ast.walk(tree):
            if isinstance(node, ast.Import):
                require(not any(a.name.startswith(module+".") for a in node.names), "unresolved submodule")
                aliases.update(alias.asname or module for alias in node.names if alias.name == module)
            if isinstance(node, ast.ImportFrom):
                require((node.module or "").split(".")[0] != module, "unresolved module alias")
        direct = set()
        for node in ast.walk(tree):
            if isinstance(node, ast.Attribute) and isinstance(node.value, ast.Name) and node.value.id in aliases:
                direct.add(node.value)
                required[coord, node.attr] += 1
        require(all(node in direct for node in ast.walk(tree) if isinstance(node, ast.Name)
                    and node.id in aliases), "indirect module use")
    actual = Counter((item["coordinate"], item["api"]) for item in rule["calls"])
    require(required and required == actual, "incomplete API reference")


def unordered(old, new, rule, measured):
    """No global sorting. Each output group must retain its own multiplicities."""
    require(set(measured) == {"effects", "emitted"} and rule["effects"]
            and measured["effects"] == rule["effects"], "downstream effects differ")
    original = old.splitlines(True)
    observed = new.splitlines(True)
    require(len(original) == len(observed), "added or missing lines")
    offset = 0
    for (header, count, name), (source, kind, emitted) in zip(rule["groups"], measured["emitted"], strict=True):
        require(kind == "set" and source == name and type(count) is int and count > 0
                and observed[offset] == original[offset] == header+"\n", "group or iteration origin changed")
        start = offset+1
        offset = start+count
        lines = observed[start:offset]
        require(len(lines) == count and Counter(lines) == Counter(original[start:offset])
                and [sha(line) for line in lines] == emitted, "element or emission trace changed")
    require(offset == len(original), "unknown output outside groups")


def _executions(bound, bundle, pack, script, jobs):
    """Recover direct arguments from the sealed source, in workspace order."""
    results = history(script)
    calls = [(i, op) for i, t in enumerate(script["rounds"]) for op in t["operations"]
             if op["tool"] not in ("message", "complete", "declare_delivery")]
    modes = dict(pack["layout"]["files"])
    routes = {e.get("tool"): e.get("route") for job in bound["jobs"].values() for e in job["events"]
              if e.get("kind") == "enter" and e.get("implemented") and e.get("parent") is not None}
    for key, (i, op) in zip(jobs, calls, strict=True):
        job = bound["jobs"][key]
        recorded = results[op["call_id"]]
        require(key.startswith(f"{i}/") and fingerprint(op["call_id"]) == job["call_sha256"]
                and fingerprint(recorded) == job["history_sha256"], "misbound recorded operation")
        if op["tool"] == "view_image":
            count, status, _ = receipts.call_tree(job["events"])
            require(count == 2 and status == 0 and job["events"][0]["tool"] == "bash"
                    and job["events"][1]["tool"] == "view_image" and job["rejection"] is None,
                    "unexpected image invocation")
            continue
        require(op["tool"] == "exec_command" and job["events"], "unrecognized operation")
        source = op["arguments"]["cmd"]
        outer = job["events"][-1].get("status")
        output = observation(recorded, outer)
        require(sha(output) == job["output_sha256"], "original output changed")
        # The pin contains argument digests. Recover the arguments only if
        # the same source reproduces every entry and return in that tree.
        events, denial, direct = compile_job(pack, bundle/"blobs", source, outer, output, routes, modes)
        receipts._tree(events, expected=job["events"])
        require(fingerprint(denial) == fingerprint(job["rejection"]) and bool(denial) == (key in bound["controls"]),
                "unproved lookup or continuation")
        yield key, source, output, events, direct


def bind(bound, *, pin, bundle, rules, observer_sha256):
    """Compile the allowed sources before launch. No candidate output is an input."""
    require(fingerprint(bound) == checked_sha(pin) and rules, "missing frozen reference")
    pack, script = sealed_bundle(bundle, bound["bundle_sha256"], bound["script_sha256"])
    jobs = sorted(bound["jobs"], key=lambda key: tuple(map(int, key.split("/"))))
    sources, outputs, trees, listings = {}, {}, {}, {}
    for key, source, output, events, direct in _executions(bound, bundle, pack, script, jobs):
        spec = rules.get(key, {})
        if key in rules:
            sources[key], outputs[key] = source, output
        for entry in events:
            tool = entry.get("tool")
            if tool not in ("ls", "python", "python3"):
                continue
            require(entry["parent"] == 0 and entry["implemented"], "unresolved nested or unavailable command")
            ident = entry["id"]
            argv = direct[ident]
            if tool == "ls":
                if "listing" in spec:
                    prefix = (e["tool"] for e in events if e["kind"] == "enter" and 0 < e["id"] < ident)
                    require(key not in listings and all(name == "chmod" for name in prefix),
                            "ambiguous listing origin")
                    listings[key] = argv
                continue
            require(key not in trees, "ambiguous Python invocation")
            if len(argv) == 1 or "version" in spec or "unordered" in spec:
                require(len(direct) == 1, "ambiguous Python input or output")
            trees[key] = python_source(source, argv)
    require(outputs.keys() == rules.keys(), "unbound policy coordinate")
    for key, spec in rules.items():
        kinds = set(spec)
        require(kinds and (kinds <= {"listing", "line"} or kinds in ({"version"}, {"unordered"})),
                "unknown or overlapping rules")
        job = bound["jobs"][key]
        if "line" in spec:
            require(job["rejection"] and set(spec["line"]) == {"prefix", "suffix"}, "no historical diagnostic")
        if "listing" in spec:
            require(key in listings, "no executed listing")
            listing_rule = spec["listing"]
            argv = listings[key]
            directory = absolute(listing_rule["directory"])
            require(len(argv) == 3 and PurePosixPath(argv[0]).name == "ls"
                    and argv[1] in ("-l", "-la", "-al"), "unsupported listing form")
            target = absolute(argv[2])
            require(all((target == directory and (absolute(name).parent == directory
                         or absolute(name) in (directory, directory.parent))) or absolute(name) == target
                        for name in listing_rule["stat"]), "stat unrelated to listing")
            if "absent" in listing_rule:
                require(target == directory and job["rejection"] and job["rejection"]["outer"] == 127
                        and job["rejection"]["id"] == 2 and
                        sum(e["kind"] == "enter" for e in job["events"]) == 3,
                        "unverified same-job consumers")
        if "version" in spec:
            api_scope(trees, key, spec["version"])
        if "unordered" in spec:
            require(key in trees, "no executed Python")
            tree = trees[key]
            sets = {target.id for node in ast.walk(tree) if isinstance(node, ast.Assign)
                    and isinstance(node.value, ast.Set) for target in node.targets if isinstance(target, ast.Name)}
            order = spec["unordered"]
            require(any(isinstance(node, ast.For) for node in ast.walk(tree)) and order["groups"]
                    and all(name in sets for _, _, name in order["groups"]),
                    "order is not from a set")
            require(set(order["effects"]) == set(jobs[jobs.index(key):]), "downstream coverage gap")
            for value in order["effects"].values():
                checked_sha(value)
    return dict(binding_sha256=pin, observer_sha256=checked_sha(observer_sha256),
                rules=deepcopy(rules), initial=pack["initial"],
                directories=list(pack["layout"]["directories"]), jobs=jobs, outputs=outputs,
                commands=sources)


def classify(policy, key, raw, proof):
    rule = policy["rules"][key]
    require(set(proof) == set(rule) | {"activity"}, "missing or extra measurement")
    old, new = policy["outputs"][key], raw.decode("utf8")
    if "unordered" in rule:
        unordered(old, new, rule["unordered"], proof["unordered"])
        return
    if "listing" in rule:
        if "absent" in rule["listing"]:
            check_mounts(policy, key, rule["listing"], proof["listing"])
        old = listing(old, rule["listing"], proof["listing"])
    if "line" in rule:
        old = diagnostic(old, policy["commands"][key], rule["line"], proof["line"])
    if "version" in rule:
        old = version(old, rule["version"], proof["version"])
    require(old == new, "additional or unexplained output difference")


def audit(bound, *, pin, bundle, original, controls, policy, policy_pin, measurements, measurement_pin):
    """An independent capability report. Never amend strict, grade, history or timing."""
    result = dict(state="blocked", strict=None, classified=[], performance_eligible=False, executed=0)
    try:
        root, seal = original
        root = Path(root)
        cap = read(root/"capture.json")
        try:
            receipts.pages(root, cap["rows"], read(root/"logical-plans.json")[bound["task"]], True, records)
        except receipts.CommandUnavailable:
            result["strict"] = "CommandUnavailable"
        history_report, payloads = expected_rejections._review(
            bound, pin=pin, bundle=bundle, original=original, controls=controls, collect=True)
        result["history"] = history_report
        require(result["strict"] and payloads, "no complete independently checked divergent run")
        require(fingerprint(policy) == checked_sha(policy_pin) == seal["environment_sha256"]
                == measurements["environment_sha256"] and policy["binding_sha256"] == pin,
                "policy was not bound before dispatch")
        receipts.retry_free(measurements)
        require(fingerprint(measurements) == checked_sha(measurement_pin)
                and measurements["observer_sha256"] == policy["observer_sha256"]
                and fingerprint(measurements["candidate"]) == fingerprint(bound["candidate"])
                and measurements["input_sha256"] == bound["input_sha256"]
                and measurements["original_run"] == seal["run_id"]
                and isinstance(measurements["observer_run"], str) and measurements["observer_run"]
                and measurements["observer_run"] not in
                {seal["run_id"], *(ctrl["run_id"] for _, ctrl in controls.values())},
                "independent measurements missing or misbound")
        proofs = measurements["observations"]
        require(proofs.keys() == payloads.keys(), "uncovered or extra observation")
        classified = []
        for identity, (activity, raw) in payloads.items():
            lane, key = identity.split(":")
            proof = proofs[identity]
            require(key in policy["rules"] and proof["activity"] == activity, "unexpected difference or activity")
            classify(policy, key, raw, proof)
            classified.append(dict(lane=int(lane), coordinate=key, kinds=sorted(policy["rules"][key]),
                                   actual=sha256(raw).hexdigest(), historical=bound["jobs"][key]["output_sha256"]))
        result.update(state="conditional", classified=classified, environment_sha256=policy_pin,
                      measurement_sha256=measurement_pin)
    except (ValueError, OSError, KeyError, IndexError, TypeError, AttributeError) as error:
        result["error"] = str(error) if type(error) is ValueError else type(error).__name__
    return result
