"""Offline checks for the language diagnostic stream, never a grading shortcut.

The caller supplies the exact script, process and output of an independently
bound command. This deliberately narrow consumer follows a literal set into
a function that appends to a list, returns it and prints each result later.
Unknown flows, aliases with mutations and partial traversals are rejected.
The VM producer itself has no such program restrictions.
"""
import ast
from collections import Counter, defaultdict
from hashlib import sha256
import json
from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[4] / "tests"))
from q1.native_observation import language_frames


def require(condition, reason):
    if not condition:
        raise ValueError(reason)


def digest(data):
    return sha256(data).hexdigest()


def fingerprint(value):
    return digest(json.dumps(value, separators=(",", ":"), ensure_ascii=False).encode())


def checked(lines, pid, source, stdout, stderr, status):
    """Check a single-source invocation against independently observed bytes."""
    rows = language_frames(lines, pid)
    sources = [r for r in rows if r[3] == "source"]
    require(len(sources) == 1 and sources[0][4][2:] == [len(source), digest(source)], "source")
    unit = 0
    ends = dict(stdout=0, stderr=0)
    for seq, site, parent, kind, data in rows:
        if kind == "unit":
            require(data in (0, sources[0][0]), "unknown source")
            unit = data
        if kind in ("call", "attr", "index", "module", "create", "iter"):
            require(unit and site[0] > 0, "unlocated operation")
        if kind == "branches":
            require(unit and data and all(line > 0 for line, col, op, result in data), "decisions")
        if kind in ends:
            raw = stdout if kind == "stdout" else stderr
            offset, length, expected = data
            require(offset == ends[kind] and 0 < length <= len(raw)-offset, "output interval")
            require(digest(raw[offset:offset+length]) == expected, "output bytes")
            ends[kind] += length
    require(ends == dict(stdout=len(stdout), stderr=len(stderr)), "incomplete output")
    final = rows[-1][4]
    require(final[0] == status and final[2:] == [digest(stdout), digest(stderr)], "exit")
    return rows


def immutable(item):
    if item[0] == "tuple":
        return tuple(map(immutable, item[2]))
    require(item[0] == "int" and type(item[1]) is int, "unsupported membership value")
    return item[1]


def lineage(rows, source):
    """Reconstruct actual visits and emissions without sorting the response.

    Each list slot is attributed at the mutation, then rechecked at function
    return, list iteration and the body executing the output. An empty visit
    contributes no output. Never pair elements by rendered text.
    """
    tree = ast.parse(source)
    literal = {}
    heads = set()
    for node in ast.walk(tree):
        if isinstance(node, ast.For):
            heads.add((node.lineno, node.col_offset))
        if isinstance(node, ast.Assign) and isinstance(node.value, ast.Set):
            target, = node.targets
            require(isinstance(target, ast.Name), "set binding")
            members = list(map(ast.literal_eval, node.value.elts))
            # The compiler can fold a constant display into a frozenset,
            # followed by SET_UPDATE. Inspect its constants without running
            # user code. Retain both the operand order and the slot order.
            constants = compile(ast.Expression(node.value), "<literal>", "eval").co_consts
            folded = [x for x in constants if type(x) is frozenset]
            require(len(folded) <= 1, "ambiguous constant display")
            slot_order = list(set(folded[0] if folded else members))
            literal[node.value.lineno, node.value.col_offset] = (
                target.id, members, slot_order)
    created, values, loaded, bound, returned = {}, {}, {}, set(), {}
    loops, active, groups, output = {}, [], [], []
    slots = defaultdict(list)
    pending = set()

    for seq, site, parent, kind, data in rows:
        if kind in ("write", "mkdir", "remove", "stderr", "raise", "exception", "iter_error"):
            raise ValueError("unexpected effect")
        if kind == "create":
            tag, oid, initial = data
            require(tag == "set" and oid not in created and not initial, "construction")
            require(tuple(site) in literal, "unknown set site")
            created[oid] = (site, *literal[tuple(site)])
            values[oid] = []
        elif kind == "insert":
            oid, item, fresh = data
            require(oid not in loaded and fresh is True, "changed or duplicate member")
            values[oid].append(item)
        elif kind == "bind" and data[1] in created:
            oid = data[1]
            if data[0] == digest(created[oid][1].encode()):
                bound.add(oid)
        elif kind == "materialize":
            _, oid, items = data
            require(oid in bound and oid not in loaded, "set snapshot")
            _, _, members, slot_order = created[oid]
            require(list(map(immutable, values[oid])) == members, "set insert order")
            keyed = {immutable(item): item for item in values[oid]}
            require(len(keyed) == len(values[oid]) == len(slot_order), "set cardinality")
            require(items == [keyed[key] for key in slot_order], "set slot order")
            loaded[oid] = items
        elif kind == "iter":
            tag, oid, items = data
            require(tuple(site) in heads and tag in ("set", "tuple", "list"), "loop site")
            group = None
            if tag == "set":
                require(oid in loaded and loaded[oid] == items, "unbound iteration")
                definition, name, members, _ = created[oid]
                require(Counter(map(immutable, items)) == Counter(members), "set membership")
                call = rows[parent-1]
                require(call[3] == "call" and data in call[4][1], "set argument")
                group = dict(name=name, object=oid, definition=definition, loop=site,
                             invocation=parent, visits=[])
                groups.append(group)
            if oid in returned:
                require(items == returned.pop(oid), "result changed before consumption")
            loops[seq] = dict(oid=oid, items=items, index=0, site=site, group=group)
        elif kind in ("yield", "body", "exhaust"):
            ident, value = data
            loop = loops[ident]
            require(site == loop["site"], "iteration site")
            i = loop["index"]
            if kind == "body":
                require(active and active.pop()[0] == ident and value in ("next", "continue"),
                        "loop body")
            elif kind == "exhaust":
                require(i == len(loop["items"]) and value is None, "lost members")
                del loops[ident]
            else:
                require(i < len(loop["items"]) and value == loop["items"][i], "yield")
                loop["index"] += 1
                visit = active[-1][1] if active else None
                if loop["group"]:
                    require(visit is None, "ambiguous nested set")
                    visit = dict(member=fingerprint(immutable(value)), lines=[], decisions=[], seq=seq)
                    loop["group"]["visits"].append(visit)
                if loop["oid"] in slots:
                    slot, visit = slots[loop["oid"]][i]
                    require(slot == value, "wrong consumer item")
                active.append((ident, visit))
        elif kind == "branches":
            if active and active[-1][1] is not None:
                active[-1][1]["decisions"].extend(data)
        elif kind in ("in", "not in"):
            x, container, result = data
            require(container[0] == "set-ref", "unresolved membership")
            present = immutable(x) in map(immutable, values[container[1]])
            require(result == ["bool", present == (kind == "in")], "membership result")
        elif kind == "append":
            oid, index, item = data
            call = rows[parent-1]
            require(call[3] == "call" and call[4][0][:2] == ["method", "append"]
                    and call[4][0][2][:2] == ["list", oid] and call[4][1] == [item]
                    and len(call[4][0][2][2]) == index, "unbound append")
            require(active and active[-1][1] is not None, "unattributed append")
            if index == 0:
                slots[oid] = []
            if oid in slots:
                require(index == len(slots[oid]), "non-contiguous production")
                slots[oid].append((item, active[-1][1]))
            pending.add(parent)
        elif kind == "return":
            if rows[parent-1][4][0][:2] == ["method", "append"]:
                require(parent in pending and data == ["NoneType"], "missing mutation")
                pending.remove(parent)
            if data[0] == "list":
                _, oid, items = data
                require(any(g["invocation"] == parent for g in groups), "unknown producer")
                require(items == [v for v, _ in slots[oid]], "result list")
                returned[oid] = items
        elif kind == "stdout":
            require(parent and rows[parent-1][4][0] == ["builtin", "print"], "output origin")
            visit = active[-1][1] if active else None
            if visit is not None:
                visit["lines"].append(data[2])
            output.append((visit is None, data[2]))
    require(not (loops or active or pending or returned), "unclosed flow")
    require(groups and len(groups) == len(created) == len(literal)
            and {g["object"] for g in groups} == set(created), "missing traversal")
    emitted = iter(output)
    for group in groups:
        header, group["header"] = next(emitted, (False, None))
        require(header, "missing group header")
        for visit in group["visits"]:
            for line in visit["lines"]:
                require(next(emitted, None) == (False, line), "reordered output")
    require(next(emitted, None) is None, "extra output")
    return groups
