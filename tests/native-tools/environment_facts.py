"""Checks shared by isolated observers. No parsing of the candidate's display."""
from pathlib import PurePosixPath

from cases import require
from registration import fingerprint
from rejection_plan import checked_sha


def fields(value, names):
    require(isinstance(value, dict) and value.keys() == set(names.split()), f"expected fields {names}")


def uint(value):
    require(type(value) is int and value >= 0, "invalid unsigned integer")
    return value


def absolute(path):
    p = PurePosixPath(path)
    require(p.root == "/" and ".." not in p.parts and str(p) == path and "\0" not in path,
            "ambiguous filesystem path")
    return p


def claim(activity, used):
    require(isinstance(activity, str) and activity.strip() and activity not in used,
            "missing or reused observer activity")
    used.add(activity)


def stream(value):
    fields(value, "count truncated events")
    events = value["events"]
    require(isinstance(events, list) and uint(value["count"]) == len(events)
            and value["truncated"] is False, "incomplete observer stream")
    return events


def effect_scope(jobs, key, rule):
    require(rule["effects"].keys() == set(jobs[jobs.index(key):]), "downstream coverage gap")
    for digest in rule["effects"].values():
        checked_sha(digest)


def effects(policy, key, rule, measured, *, directory=None, absent=()):
    """Compare against precommitted independent effects including the producer."""
    effect_scope(policy["jobs"], key, rule)
    require(measured.keys() == rule["effects"].keys(), "missing or extra measured job")
    enumerated = False
    for coord, fact in measured.items():
        fields(fact, "call_sha256 tree_sha256 control_sha256 writes_sha256 consumed_sha256 "
                     "delivery_sha256 display_consumed accesses")
        require(fingerprint(fact) == rule["effects"][coord] and fact["display_consumed"] is False,
                "changed downstream effects or ordered display consumer")
        scope = policy["scope"][coord]
        require(fact["call_sha256"] == scope["call"] and fact["tree_sha256"] == scope["tree"]
                and fact["delivery_sha256"] == policy["delivery"], "misbound job or delivery")
        for field in ("control_sha256", "writes_sha256", "consumed_sha256"):
            checked_sha(fact[field])
        for event in stream(fact["accesses"]):
            fields(event, "op path status")
            path, op = absolute(event["path"]), event["op"]
            uint(event["status"])
            require(op in ("traverse", "enumerate", "read", "stat", "exec", "create", "write",
                           "remove", "chmod", "rename-from", "rename-to"), "unknown access type")
            if directory is None:
                continue
            if coord == key and path == directory and op == "enumerate":
                require(not enumerated and event["status"] == 0, "ambiguous enumeration")
                enumerated = True
                continue
            require(not any(path.is_relative_to(d) for d in absent), "access to omitted directory")
            if op == "traverse":
                continue
            require(path not in (directory, directory.parent)
                    and not any(d.is_relative_to(path) for d in absent), "directory metadata dependency")
            if path.parent == directory.parent:
                require(op not in ("create", "remove", "rename-from", "rename-to"),
                        "parent modification or inheritance dependency")
    require(directory is None or enumerated, "missing actual enumeration")
