"""Reference calls and internal iteration observations for the offline review."""
import ast
from collections import Counter
from hashlib import sha256
import re

from cases import require
from environment_facts import claim, effects, fields, stream, uint
from registration import fingerprint
from rejection_plan import checked_sha


def _typed(value):
    kind = value["type"]
    if kind in ("tuple", "list"):
        fields(value, "type items")
        require(isinstance(value["items"], list), "invalid sequence")
        for part in value["items"]:
            _typed(part)
        return
    checked_sha(value["sha256"])
    if kind in ("ndarray", "scalar"):
        fields(value, "type dtype shape sha256")
        require(re.fullmatch(r"[<>=|][biufc][1-9]\d*", value["dtype"])
                and isinstance(value["shape"], list) and (kind != "scalar" or value["shape"] == []),
                "missing array representation")
        for dim in value["shape"]:
            uint(dim)
    elif kind == "exception":
        fields(value, "type class sha256")
        require(re.fullmatch(r"[\w.]+", value["class"]), "unknown exception")
    else:
        fields(value, "type sha256")
        require(kind in ("NoneType", "bool", "int", "float", "str", "bytes", "slice", "OGridClass"),
                "unrecognized value type")


def _site(node):
    return node.lineno, node.col_offset


def api_sites(trees, key, module):
    """Return syntax coordinates, never a replacement for a runtime stream."""
    require(module.isidentifier(), "invalid module")
    expected = ast.parse(f"import {module}; print({module}.__version__)")
    require(key in trees and ast.dump(trees[key]) == ast.dump(expected), "not a pure version query")
    sites = {}
    repeatable = set()
    for coord, tree in trees.items():
        if coord == key:
            continue
        aliases = set()
        for node in ast.walk(tree):
            if isinstance(node, ast.Import):
                require(not any(a.name.startswith(module+".") for a in node.names), "unresolved submodule")
                aliases.update(a.asname or module for a in node.names if a.name == module)
            if isinstance(node, ast.ImportFrom):
                require((node.module or "").split(".")[0] != module, "unresolved module alias")
        if not aliases:
            continue
        for block in ast.walk(tree):
            if isinstance(block, (ast.For, ast.While, ast.FunctionDef, ast.Lambda, ast.ListComp,
                                  ast.GeneratorExp, ast.DictComp, ast.SetComp)):
                repeatable.update((coord, _site(n)) for n in ast.walk(block) if isinstance(n, ast.Attribute))
        # Follow direct module results through ordinary assignments. An
        # unrecognised member of an array cannot disappear from the trace.
        arrays = set()
        for node in sorted((n for n in ast.walk(tree) if isinstance(n, ast.Assign)), key=_site):
            names = {x.id for x in ast.walk(node.value) if isinstance(x, ast.Name)}
            if names & (aliases | arrays):
                arrays.update(x.id for target in node.targets for x in ast.walk(target)
                              if isinstance(x, ast.Name) and isinstance(x.ctx, ast.Store))
        direct = set()
        for node in ast.walk(tree):
            if isinstance(node, ast.Attribute):
                if isinstance(node.value, ast.Name) and node.value.id in aliases:
                    direct.add(node.value)
                    sites[coord, _site(node), node.attr] = None
                elif node.attr in ("shape", "sum", "reshape") or (
                        isinstance(node.value, ast.Name) and node.value.id in arrays):
                    sites[coord, _site(node), node.attr] = "ndarray"
            if (isinstance(node, ast.Subscript) and isinstance(node.value, ast.Attribute)
                    and node.value.attr == "ogrid" and isinstance(node.value.value, ast.Name)
                    and node.value.value.id in aliases):
                sites[coord, _site(node), "ogrid.getitem"] = "OGridClass"
        require(all(node in direct for node in ast.walk(tree) if isinstance(node, ast.Name)
                    and node.id in aliases), "indirect module use")
    return sites, repeatable


def api_scope(trees, key, rule):
    """Associate dynamic references with executed syntax, including array members."""
    fields(rule, "module release artifact reference_release reference_artifact reference_run calls")
    require(isinstance(rule["reference_run"], str) and rule["reference_run"].strip(), "invalid reference")
    for name in ("release", "reference_release"):
        require(re.fullmatch(r"[\w.+-]+", rule[name]), "invalid release")
    checked_sha(rule["artifact"])
    checked_sha(rule["reference_artifact"])
    sites, repeatable = api_sites(trees, key, rule["module"])
    actual = set()
    previous = (-1, -1)
    for i, call in enumerate(stream(rule["calls"])):
        fields(call, "ordinal coordinate site api receiver args kwargs outcome value")
        coord, api = call["coordinate"], call["api"]
        position = tuple(map(int, coord.split("/")))
        require(uint(call["ordinal"]) == i and position >= previous, "unordered API reference")
        previous = position
        site = tuple(uint(x) for x in call["site"])
        require((coord, site, api) in sites and ((coord, site, api) not in actual or (coord, site) in repeatable),
                "unknown or repeated API site")
        actual.add((coord, site, api))
        receiver = call["receiver"]
        kind = sites[coord, site, api]
        if kind is not None:
            _typed(receiver)
            require(receiver["type"] == kind, "wrong API receiver")
        else:
            require(receiver is None, "unexpected receiver")
        require(isinstance(call["args"], list) and isinstance(call["kwargs"], dict), "missing typed arguments")
        for arg in (*call["args"], *call["kwargs"].values(), call["value"]):
            _typed(arg)
        require(call["outcome"] == ("raise" if call["value"]["type"] == "exception" else "return"),
                "ambiguous API outcome")
    require(sites and actual == sites.keys(), "missing or extra API site")


def version(old, rule, measured, policy, key, used):
    fields(measured, "loads probe status calls")
    require(old == rule["reference_release"]+"\n" and measured["probe"] == rule["release"]+"\n"
            and uint(measured["status"]) == 0, "invalid independent version probe")
    reference = stream(rule["calls"])
    coords = {key, *(c["coordinate"] for c in reference)}
    require(measured["loads"].keys() == coords, "missing or extra module load")
    for coord, load in measured["loads"].items():
        fields(load, "activity call_sha256 tree_sha256 module release artifact")
        claim(load["activity"], used)
        scope = policy["scope"][coord]
        require(load["call_sha256"] == scope["call"] and load["tree_sha256"] == scope["tree"]
                and all(load[k] == rule[k] for k in ("module", "release", "artifact")),
                "misbound loaded module")
    calls = stream(measured["calls"])
    require(len(calls) == len(reference), "missing or extra API calls")
    for observed, expected in zip(calls, reference, strict=True):
        fields(observed, "activity call")
        require(observed["activity"] == measured["loads"][expected["coordinate"]]["activity"]
                and fingerprint(observed["call"]) == fingerprint(expected),
                "API order, identity, type, argument or result changed")
    return measured["probe"]


def iteration_sources(tree, groups):
    """Resolve literal sets consumed by a loop, directly or via a print-only group loop."""
    assignments = {}
    for node in tree.body:
        if isinstance(node, ast.Assign) and len(node.targets) == 1 and isinstance(node.targets[0], ast.Name):
            name = node.targets[0].id
            if isinstance(node.value, ast.Set):
                require(name not in assignments, "redefined set")
                assignments[name] = node.value
    origins = {}
    for loop in tree.body:
        if not isinstance(loop, ast.For):
            continue
        if isinstance(loop.iter, ast.Name) and loop.iter.id in assignments:
            require(loop.iter.id not in origins, "repeated iterator")
            origins[loop.iter.id] = loop
        if not (isinstance(loop.iter, ast.List) and isinstance(loop.target, ast.Tuple)):
            continue
        label, data = loop.target.elts
        header, emit = loop.body
        require(isinstance(header, ast.Expr) and ast.unparse(header.value) == f"print({label.id})"
                and isinstance(emit, ast.For) and isinstance(emit.iter, ast.Call)
                and isinstance(emit.iter.func, ast.Name) and len(emit.iter.args) == 1
                and ast.unparse(emit.iter.args[0]) == data.id, "unresolved group consumer")
        fn, = [x for x in tree.body if isinstance(x, ast.FunctionDef) and x.name == emit.iter.func.id]
        var, = fn.args.args
        aliases, loops = {var.arg}, []
        for stmt in fn.body:
            if isinstance(stmt, ast.For) and isinstance(stmt.iter, ast.Name) and stmt.iter.id in aliases:
                loops.append(stmt)
            require(not any(isinstance(n, ast.Name) and isinstance(n.ctx, ast.Store)
                            and n.id in aliases for n in ast.walk(stmt)), "iterator source rebound")
            if isinstance(stmt, ast.Assign) and isinstance(stmt.value, ast.Name) and stmt.value.id in aliases:
                aliases.update(t.id for t in stmt.targets if isinstance(t, ast.Name))
        iterator, = loops
        for pair, (title, _, name) in zip(loop.iter.elts, groups, strict=True):
            require(isinstance(pair, ast.Tuple) and len(pair.elts) == 2 and ast.literal_eval(pair.elts[0]) == title
                    and isinstance(pair.elts[1], ast.Name) and pair.elts[1].id == name and name not in origins,
                    "unbound group or iteration variable")
            origins[name] = iterator
    require(groups and len(groups) == len(origins) and set(origins) == {g[2] for g in groups},
            "missing or extra iterator")
    result = {}
    for header, count, name in groups:
        require(name in assignments and uint(count) > 0 and isinstance(header, str) and "\n" not in header,
                "unbound literal set")
        literal = assignments[name]
        require(sum(isinstance(n, ast.Name) and n.id == name and isinstance(n.ctx, ast.Store)
                    for n in ast.walk(tree)) == 1, "set reassigned")
        members = ast.literal_eval(literal)
        require(len(members) == len(literal.elts), "duplicate literal")
        result[name] = dict(definition=list(_site(literal)), loop=list(_site(origins[name])),
                            members=sorted(fingerprint(x) for x in members))
    return result


def unordered(old, new, rule, measured, policy, key):
    fields(measured, "activity call_sha256 tree_sha256 iterations effects")
    scope = policy["scope"][key]
    require(measured["call_sha256"] == scope["call"] and measured["tree_sha256"] == scope["tree"],
            "wrong iteration command")
    effects(policy, key, rule, measured["effects"])
    original, observed = old.splitlines(True), new.splitlines(True)
    require(len(original) == len(observed), "added or missing lines")
    offset = 0
    objects = set()
    for (header, count, name), event in zip(rule["groups"], stream(measured["iterations"]), strict=True):
        fields(event, "name type definition loop object iterated visits")
        origin = policy["origins"][key][name]
        claim(event["object"], objects)
        require(event["name"] == name and event["type"] == "set" and event["object"] == event["iterated"]
                and all(fingerprint(event[f]) == fingerprint(origin[f]) for f in ("definition", "loop")),
                "iteration origin changed")
        visited, emitted = [], []
        for visit in stream(event["visits"]):
            fields(visit, "member lines")
            visited.append(checked_sha(visit["member"]))
            require(isinstance(visit["lines"], list), "missing iteration emissions")
            emitted.extend(visit["lines"])
        require(sorted(visited) == origin["members"], "changed set membership or incomplete visitation")
        require(observed[offset] == original[offset] == header+"\n", "changed group")
        start = offset+1
        offset = start+count
        lines = observed[start:offset]
        require(len(lines) == count and Counter(lines) == Counter(original[start:offset])
                and [sha256(line.encode()).hexdigest() for line in lines] == emitted,
                "element, multiplicity or emission trace changed")
    require(offset == len(original), "unknown output outside groups")
