"""Offline classification of independently measured environment differences.

Only an already checked rejection tree with exact controls is eligible. Keep
the original outcomes separate, including every mismatching byte digest.
"""
import ast
from copy import deepcopy
from hashlib import sha256
from pathlib import Path, PurePosixPath
import re

from cases import require
from evidence import read, records
from environment_facts import absolute, claim, effect_scope, fields, uint
from environment_listing import LONG as LONG, check_mounts as check_mounts, listing
from environment_python import api_scope, iteration_sources, unordered, version
import expected_rejections
import receipts
from registration import fingerprint
from rejection_plan import checked_sha, commands, compile_job, history, observation, sealed_bundle


def sha(text):
    return sha256(text.encode()).hexdigest()


def line_rule(rule, cmd):
    require("\n" not in cmd and "\r" not in cmd, "ambiguous diagnostic source")
    if rule.get("kind") == "virtual":
        fields(rule, "kind entry command_sha256 bridge parser first")
        require(rule["entry"] == "Script::bash_group" and rule["command_sha256"] == sha(cmd)
                and 1 < uint(rule["first"]) < 2**32-1, "unbound virtual entry or source")
        checked_sha(rule["bridge"])
        checked_sha(rule["parser"])
    else:
        fields(rule, "prefix suffix")
        require(re.fullmatch(r"\{\n+", rule["prefix"]) and rule["suffix"] == "\n}", "unsupported grouping")


def diagnostic(old, cmd, rule, trace, *, policy=None, key=None, used=None):
    line_rule(rule, cmd)
    matches = list(re.finditer(r"^(?:/[\w./-]+|bash|sh): line ([0-9]+): .+: "
                               r"(?:Permission denied|command not found)$", old, re.M))
    require(len(matches) == 1 and matches[0][1] == "1", "ambiguous diagnostic")
    left, right = matches[0].span(1)

    def at(line):
        return old[:left]+str(line)+old[right:]

    if "prefix" in rule:
        fields(trace, "source offset")
        prefix = rule["prefix"]
        require(trace["source"] == prefix+cmd+rule["suffix"]
                and uint(trace["offset"]) == len(prefix.encode()), "unproven literal source map")
        return at(1+prefix.count("\n"))

    fields(trace, "elf_sha256 bridge parser probes")
    require(trace["elf_sha256"] == policy["image"] and trace["bridge"] == rule["bridge"]
            and trace["parser"] == rule["parser"] and len(trace["probes"]) == 4,
            "wrong parser build or missing displacement probe")
    scope = policy["scope"][key]
    for index, probe in enumerate(trace["probes"]):
        fields(probe, "entry source offset first line activity tree_sha256 status output_sha256")
        claim(probe["activity"], used)
        entry, first = ("Script::new", 1) if index < 2 else (rule["entry"], rule["first"])
        shift = index % 2
        require(probe["source"] == "\n"*shift+cmd and uint(probe["offset"]) == 0
                and probe["entry"] == entry and uint(probe["first"]) == first
                and uint(probe["line"]) == first+shift and uint(probe["status"]) == scope["status"]
                and probe["tree_sha256"] == scope["tree"]
                and probe["output_sha256"] == sha(at(first+shift)), "virtual diagnostic probe differs")
    return at(trace["probes"][2]["line"])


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
        yield key, source, output, events, direct, modes


def bind(bound, *, pin, bundle, rules, observer_sha256):
    """Compile the allowed sources before launch. No candidate output is an input."""
    require(fingerprint(bound) == checked_sha(pin) and rules, "missing frozen reference")
    pack, script = sealed_bundle(bundle, bound["bundle_sha256"], bound["script_sha256"])
    jobs = sorted(bound["jobs"], key=lambda key: tuple(map(int, key.split("/"))))
    sources, outputs, trees, listings = {}, {}, {}, {}
    inventory = {p: dict(sha256=h, size=(bundle/"blobs"/h).stat().st_size)
                 for p, h in pack["initial"].items()}
    origins = {}
    for key, source, output, events, direct, modes in _executions(bound, bundle, pack, script, jobs):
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
                    require(not any(e.get("tool") == "chmod" and e["id"] > ident for e in events),
                            "mode changes after listing")
                    listings[key] = argv, {p: dict(v, mode=modes[p]) for p, v in inventory.items()}, entry["argv_sha256"]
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
            require(job["rejection"], "no historical diagnostic")
            line_rule(spec["line"], sources[key])
        if "listing" in spec:
            require(key in listings, "no executed listing")
            listing_rule = spec["listing"]
            argv, files, digest = listings[key]
            directory = absolute(listing_rule["directory"])
            require(len(argv) == 3 and PurePosixPath(argv[0]).name == "ls"
                    and argv[1] in ("-l", "-la", "-al"), "unsupported listing form")
            target = absolute(argv[2])
            is_dir = target == directory
            if is_dir:
                require("a" in argv[1] and str(directory) in pack["layout"]["directories"],
                        "incomplete inventory scope")
                selected = {p: v for p, v in files.items() if absolute(p).parent == directory}
                paths = set(selected) | {str(directory), str(directory.parent)}
                if "reference" in listing_rule:
                    names = "directory stat reference accounting effects"
                    if "absent" in listing_rule:
                        names += " absent mounts"
                    if "parent" in listing_rule:
                        names += " parent identity"
                    fields(listing_rule, names)
                    effect_scope(jobs, key, listing_rule)
                else:
                    # An old plan can be inspected for coverage but cannot
                    # authorize a new structural exception after dispatch.
                    fields(listing_rule, "directory stat" + (" absent mounts" if "absent" in listing_rule else ""))
                if "absent" in listing_rule:
                    require(job["rejection"] and job["rejection"]["outer"] == 127
                            and job["rejection"]["id"] == 2 and
                            sum(e["kind"] == "enter" for e in job["events"]) == 3,
                            "unverified same-job consumers")
            else:
                fields(listing_rule, "directory stat")
                require(target.parent == directory and str(target) in files, "unbound listing target")
                selected = {str(target): files[str(target)]}
                paths = set(selected)
            require(listing_rule["stat"].keys() == paths, "incomplete listing path scope")
            listings[key] = dict(target=str(target), argv=digest, files=selected, inventory=files)
        if "version" in spec:
            api_scope(trees, key, spec["version"])
            require(outputs[key] == spec["version"]["reference_release"]+"\n",
                    "version reference differs from the original")
        if "unordered" in spec:
            require(key in trees, "no executed Python")
            order = spec["unordered"]
            fields(order, "groups effects")
            origins[key] = iteration_sources(trees[key], order["groups"])
            effect_scope(jobs, key, order)
    scope = {k: dict(call=j["call_sha256"], tree=fingerprint(j["events"]), status=j["events"][-1]["status"])
             for k, j in bound["jobs"].items()}
    return dict(binding_sha256=pin, observer_sha256=checked_sha(observer_sha256), scope=scope,
                image=bound["candidate"]["elf_sha256"], delivery=bound["delivery"]["sha256"],
                rules=deepcopy(rules), initial=pack["initial"],
                directories=pack["layout"]["directories"], listings=listings, origins=origins, jobs=jobs, outputs=outputs,
                commands=sources)


def classify(policy, key, raw, proof, used=None):
    if used is None:
        used = {proof["activity"]}
    rule = policy["rules"][key]
    require(set(proof) == set(rule) | {"activity"}, "missing or extra measurement")
    old, new = policy["outputs"][key], raw.decode("utf8")
    if "unordered" in rule:
        claim(proof["unordered"]["activity"], used)
        unordered(old, new, rule["unordered"], proof["unordered"], policy, key)
        return
    if "listing" in rule:
        claim(proof["listing"]["activity"], used)
        old = listing(old, rule["listing"], proof["listing"], policy=policy, key=key)
    if "line" in rule:
        old = diagnostic(old, policy["commands"][key], rule["line"], proof["line"],
                         policy=policy, key=key, used=used)
    if "version" in rule:
        old = version(old, rule["version"], proof["version"], policy, key, used)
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
                and measurements["timed"] is False
                and measurements["observer_sha256"] == policy["observer_sha256"]
                and fingerprint(measurements["candidate"]) == fingerprint(bound["candidate"])
                and measurements["input_sha256"] == bound["input_sha256"]
                and measurements["original_run"] == seal["run_id"]
                and isinstance(measurements["observer_run"], str) and measurements["observer_run"]
                and measurements["observer_run"] not in
                {seal["run_id"], *(ctrl["run_id"] for _, ctrl in controls.values())},
                "independent measurements missing or misbound")
        for spec in policy["rules"].values():
            if "version" in spec:
                require(spec["version"]["reference_run"] not in
                        {measurements["observer_run"], seal["run_id"], *(c["run_id"] for _, c in controls.values())},
                        "reference reused the measured run")
        proofs = measurements["observations"]
        require(proofs.keys() == payloads.keys(), "uncovered or extra observation")
        used = {job["activity"] for row in cap["rows"]
                for job in row["mechanisms"]["tool_audit"]["native_dispatch"]["jobs"]}
        used.update(d["control_activity"] for d in history_report["details"])
        classified = []
        for identity, (activity, raw) in payloads.items():
            lane, key = identity.split(":")
            proof = proofs[identity]
            require(key in policy["rules"] and proof["activity"] == activity, "unexpected difference or activity")
            classify(policy, key, raw, proof, used)
            classified.append(dict(lane=int(lane), coordinate=key, kinds=sorted(policy["rules"][key]),
                                   actual=sha256(raw).hexdigest(), historical=bound["jobs"][key]["output_sha256"]))
        result.update(state="conditional", classified=classified, environment_sha256=policy_pin,
                      measurement_sha256=measurement_pin)
    except (ValueError, OSError, KeyError, IndexError, TypeError, AttributeError) as error:
        result["error"] = str(error) if type(error) is ValueError else type(error).__name__
    return result
