#!/usr/bin/env python3
"""Differential protocol probes. The host test never certifies guest isolation alone."""
import argparse
from hashlib import sha256
import json
import os
from pathlib import Path
import subprocess as sp
import traceback

from cases import decode, parse, require, unique
from evidence import digest, read, review_pair
from isolation import private_output
from protocol_build import BASE, PACKAGES, build, interval, profiler, revision
from protocol_cases import (EDIT, LONG_SQL, NESTED, OUT, REPEAT, SLEEP, SQL, TRANSFER, WRITE,
                            database, matrix, request, wire)


def delta(r):
    return bool(r["writes"] or r["mkdirs"] or r["removes"])


def error(r):
    require(r is not None and 0 < r["status"] <= 255 and decode(r["stderr_b64"])
            and not delta(r), "expected explicit diagnostic with no effects")


def success(r, out):
    require(r["status"] == 0 and decode(r["stdout_b64"]) == out and
            not r["stderr_b64"], "unexpected output or diagnostic")


def check(pkg, rule, r):
    if rule == "none":
        require(r is None, "unknown command claimed")
        return
    require(r is not None and 0 <= r["status"] <= 255, "missing or invalid status")
    if rule in ("error", "deny"):
        error(r)
    elif rule == "ok":
        success(r, OUT[pkg])
        require(not delta(r), "unexpected effects")
    elif rule == "binary":
        success(r, dict(core=b"\xff\xfe\x00\x80", data=b"//4AgA==\n",
                        language=b"42\n", build=b"ok\n")[pkg])
    elif rule == "delta":
        require(r["status"] == 0, "delta failed")
        if pkg == "core":
            require(set(r["mkdirs"]) == {"/work/d"} and r["removes"] == ["/work/x"]
                    and set(r["writes"]) == {"/work/d/y"}
                    and decode(r["writes"]["/work/d/y"]["data_b64"]) == b"\xff\x00", "tree delta")
        else:
            require(set(r["writes"]) == {"/work/x"} and not r["mkdirs"] and not r["removes"]
                    and decode(r["writes"]["/work/x"]["data_b64"]) ==
                    (b"new" if pkg == "language" else b"new\n"), "file delta")
    elif rule == "read":
        require(r["status"] == 0 and r["stdout_b64"] and not delta(r), "permitted read")


def compare(pkg, test, old, new, raw, row, *, linked=True):
    row["wire_diff"] = differences(old, new)
    row["native_diff"] = differences(new, raw) if test.native is not None else None
    require(old == new, "wire regression")
    check(pkg, test.rule, new)
    if test.native is None:
        return
    if not linked:
        raise RuntimeError("native adapter not linked: "+pkg)
    if test.projection:
        error(new)
        if test.projection == "transport limit only" or pkg == "data":
            check(pkg, "ok", raw)
        else:
            # A missing Makefile is a command error even after supplying defaults.
            if test.name in ("missing-files", "missing-dirs"):
                error(raw)
            else:
                check(pkg, "ok", raw)
    else:
        require(raw == new, "native result differs")


def differences(a, b):
    if a is None or b is None:
        return [] if a == b else ["ownership"]
    return sorted(k for k in a.keys() | b.keys() if a.get(k) != b.get(k))


def pages(h, size):
    reads = [(int(p), n) for op, p, n in h["events"] if op == "page"]
    if not reads:
        raise RuntimeError("no observed page reads")
    require(all(off >= 0 and n > 0 and off+n <= size for off, n in reads), "page evidence")
    touched = {i for off, n in reads for i in range(off//4096, (off+n-1)//4096+1)}
    require(sum(n for _, n in reads) < min(size, 1 << 20) and len(touched)*4096 < size
            and not any(op == "attempt" and p == "/work/catalog" for op, p, _ in h["events"]),
            "database materialized or whole-file read attempted")
    return dict(db_bytes=size, distinct_pages=len(touched), calls=len(reads),
                page_bytes=sum(n for _, n in reads))


def delivery_poll(control):
    poll = control.get("first_write_poll")
    if not poll or poll > control["polls"]:
        raise RuntimeError("no poll before first write")
    return poll


def before_commit(control, replay):
    events = control["events"]
    first = next(i for i, e in enumerate(events) if e[0] == "write")
    prefix = events[:first]
    if not any(e[:2] == ["stat", "/work/b"] for e in prefix):
        raise RuntimeError("no second-path preflight")
    require(replay["events"] == prefix + [["trigger", "", delivery_poll(control)]],
            "injection did not reach the same pre-commit boundary")


def stopped(r, h, signal=False):
    require(h["signal" if signal else "cancel"] and r["status"] == 130 and not delta(r)
            and not r["stdout_b64"] and not any(op in ("write", "remove", "mkdir", "chmod")
                                                for op, _, _ in h["events"]), "late result or effects")


def clean(m):
    if not {"json", "base64"} <= m.get("codec_entries", {}).keys():
        raise RuntimeError("missing codec profile")
    require(not any(m["codec_entries"].values()), "inner codec activity")


def run_one(binary, directory, kind, pkg, body, action, at, db, profile, tool):
    directory.mkdir()
    (directory/"input").write_bytes(body)
    cmd = [binary, kind, pkg, action, str(at)]
    if db:
        cmd.append(db)
    env = dict(os.environ, LLVM_PROFILE_FILE=str(directory/"driver.profraw") if profile else "/dev/null")
    env.pop("PROBE_INTERVAL", None)
    if profile:
        env["PROBE_INTERVAL"] = "1"
    with (directory/"receipt").open("wb") as out, (directory/"stderr").open("wb") as err:
        sp.run(cmd, cwd=directory, input=body, env=env, stdout=out, stderr=err, check=True, timeout=30)
    record = json.loads((directory/"receipt").read_bytes(), object_pairs_hook=unique)
    r, m, h = record["result"], record["measure"], record["hooks"]
    if kind == "wire" and r is not None:
        r = parse(decode(r))
    if kind in ("raw", "session") and action != "inputs" and r is not None:
        r = parse(wire(r))
    if profile:
        m["codec_entries"] = interval(directory, tool)
        (directory/"driver.profraw").unlink(missing_ok=True)
        (directory/"profile.txt").unlink()
    return r, m, h


class Suite:
    def __init__(self, root, bins, packages):
        self.root, self.bins, self.packages = root, bins, packages
        self.tool = profiler()
        self.db = root/"catalog"
        database(self.db)
        self.rows = []
        self.controls = False

    def case(self, name, callback, *args):
        self.row = {"case": name, "arms": {}, "state": "unverified"}
        self.rows.append(self.row)
        self.folder = self.root/name
        self.folder.mkdir()
        try:
            callback(*args)
            self.row["state"] = "passed"
        except Exception as exc:
            if isinstance(exc, (ValueError, sp.TimeoutExpired, sp.CalledProcessError)):
                self.row["state"] = "failed"
            self.row["reason"] = str(exc)
            (self.folder/"error").write_text(traceback.format_exc())
        (self.folder/"result.json").write_bytes(wire(self.row))
        print(name, self.row["state"], flush=True)

    def call(self, label, rev, kind, pkg, body, action="plain", at=0, db=False, profile=False):
        if kind == "raw" and pkg not in self.packages:
            raise RuntimeError("native adapter not linked: "+pkg)
        if profile and not self.controls and kind != "calibrate":
            raise RuntimeError("instrumentation not calibrated")
        require(label not in self.row["arms"], "duplicate protocol arm")
        arm = dict(input_sha256=sha256(body).hexdigest(), action=action, at=at, kind=kind, owner=pkg)
        self.row["arms"][label] = arm
        r, m, h = run_one(self.bins[rev], self.folder/label, kind, pkg, body, action, at,
                          self.db if db else None, profile, self.tool)
        arm.update(measure=m, hooks=h, result_sha256=sha256(wire(r)).hexdigest())
        if isinstance(r, dict):
            arm.update(status=r["status"], stdout=len(decode(r["stdout_b64"])),
                       stderr=len(decode(r["stderr_b64"])),
                       written=sum(len(decode(f["data_b64"])) for f in r["writes"].values()))
        for op in ("read", "write"):
            m[op+"_bytes"] = sum(n for event, _, n in h["events"] if event == op)
        if db:
            m.update(pages(h, self.db.stat().st_size))
        return r, m, h

    def calibrate(self):
        for rev in self.bins:
            for sign in ("positive", "negative"):
                r, m, _ = self.call(rev+"-"+sign, rev, "calibrate", sign, b"\xff\x00", profile=True)
                if sign == "positive":
                    require(r == 2 and min(m["codec_entries"].values()) > 0, "codec positive control")
                else:
                    require(r == 2, "copy control")
                    clean(m)
        self.controls = True

    def parity(self, pkg, test):
        self.row.update(projection=test.projection, rule=test.rule)
        old, new = [self.call(k, k, "wire", pkg, test.body, profile=test.name == "delta")[0]
                    for k in ("old", "new")]
        raw = None
        if test.native is not None and pkg in self.packages:
            require_profile = test.name == "delta" or (test.name == "binary" and pkg != "data")
            raw, m, _ = self.call("raw", "new", "raw", pkg, wire(test.native), profile=require_profile)
            if require_profile:
                clean(m)
            if test.name in ("default", "other-owner"):
                owners = [p for p, flag in m["owners"] if flag]
                require(owners == ([] if test.rule == "none" else [pkg]), "ownership collision")
        compare(pkg, test, old, new, raw, self.row, linked=pkg in self.packages)

    def guest(self, point, native, original, script):
        if not all((point, native, original, script)):
            raise RuntimeError("paired guest evidence or pinned artifacts missing")
        settings = read(point/"settings.json")
        source = read(script)
        require(settings["native"] == digest(native) and settings["original"] == digest(original)
                and settings["script_blob"] == digest(script)
                and settings["script_sha256"] == source["script_sha256"]
                and set(settings["plans"]) == {"original", "native"}, "unmatched guest artifacts")
        result = review_pair(point, settings, source)
        require(result["legacy_match"], "protocol command or delivery bytes differ")
        guest = result["native"]
        if not result["command_pairs"] or not guest["calls"].get("native_run"):
            raise RuntimeError("no paired native call evidence")
        if guest["unverified_dispatch_lanes"]:
            raise RuntimeError("inner dispatch not observed")
        self.row.update(comparison=result, elf=settings["native"])

    def active(self, name, pkg, req, kind="session"):
        def run(action="plain", at=0, rev="new"):
            def invoke(which, poll):
                return self.call(which+"-"+action, which, kind, pkg, wire(req), action, poll,
                                 db=req is SQL, profile=True)
            if kind == "session" and action != "plain":
                # Preserve the original error path even if its polling frequency differs.
                baseline_poll = delivery_poll(oh) if action == "before-commit" else (
                    oh["polls"]//2 if action == "mid" else at)
                baseline = invoke("old", baseline_poll)
                current = invoke("new", at)
                self.row.setdefault("injection_diff", {})[action] = differences(baseline[0], current[0])
                return current
            return invoke(rev, at)

        if kind == "session":
            old, om, oh = run(rev="old")
        r, m, h = run()
        events = h["events"]
        if kind == "session":
            self.row["session_diff"] = differences(old, r)
            require(old == r, "session behavior changed")
        if name == "transfer":
            # BASE uses execute_data's typed structs with Base64 payloads,
            # not the JSON round trip used by the language delivery control.
            counts = om["codec_entries"]
            require(om["read_bytes"] == om["write_bytes"] == 32768
                    and all(counts[k] > 0 for k in ("base64", "encode", "decode"))
                    and all(counts[k] == 0 for k in ("json", "to_vec", "from_slice")), "baseline transfer")
            require(m["read_bytes"] == m["write_bytes"] == 32768 and
                    decode(r["writes"]["/work/x"]["data_b64"]) == b"b\n"*16384
                    and r["status"] == 0, "wrong sparse transfer")
        elif name == "dependencies":
            success(r, b"stage\ndone\n")
            reads = [p for op, p, n in events if op == "read"]
            require(sorted(reads) == ["/work/Makefile", "/work/leaf"], "dependency selection")
        elif name == "inputs":
            # Both discovery APIs return missing paths. Ask before and after
            # supplying the leaf. The actual execution above uses all inputs.
            for tag, missing in (("sparse", True), ("complete", False)):
                files = req["files"].copy()
                if missing:
                    del files["/work/leaf"]
                body = wire(dict(req, files=files))
                before, after = [self.call(k+"-discover-"+tag, k, "discover", pkg, body)[0]
                                 for k in ("old", "new")]
                paths, pm, _ = self.call("new-inputs-"+tag, "new", kind, pkg, body, "inputs", profile=True)
                require(before == after == paths, "discovery changed")
                require(len(paths) == len(set(paths)) and ("/work/leaf" in paths) == missing
                        and "/work/unrelated" not in paths, "nested dependency discovery")
                clean(pm)
            success(r, b"stage\ndone\n")
        elif name == "repeat":
            success(r, b"1\n2\n3\n")
        elif name == "sparse":
            success(r, b"42\n")
            cancelled, cm, ch = run("stop-page")
            stopped(cancelled, ch)
            clean(cm)
        elif name == "delivery":
            require(min(om["codec_entries"].values()) > 0, "baseline JSON transfer")
            require(r["status"] == 0 and set(r["writes"]) == {"/work/a", "/work/b"}
                    and h["polls"] > 0, "two-write control")
            # Locate the final poll while there have been no writes yet.
            late, lm, lh = run("before-commit", delivery_poll(h))
            stopped(late, lh)
            before_commit(h, lh)
            partial, pm, ph = run("fail-second")
            require(partial["status"] != 0 and partial["stderr_b64"] and
                    set(partial["writes"]) == {"/work/a"} and
                    decode(partial["writes"]["/work/a"]["data_b64"]) == b"1" and
                    [e for e in ph["events"] if e[0] in ("write", "reject")] ==
                    [["write", "/work/a", 1], ["reject", "/work/b", 1]], "partial commit misreported")
            clean(lm)
            clean(pm)
        elif name == "slow":
            require(r["status"] == 0 and r["writes"], "edit control")
            cancelled, cm, ch = run("slow-read")
            require(cm["read_bytes"] == 2, "slow input was not read")
            stopped(cancelled, ch)
            clean(cm)
        elif name in ("long-sql", "loop"):
            success(r, b"164389702500\n" if name == "long-sql" else b"49995000\n")
            if h["polls"] < 6:
                raise RuntimeError("in-flight poll not demonstrated")
            n = h["polls"]//2
            cancelled, cm, ch = run("mid", n)
            stopped(cancelled, ch)
            require(["trigger", "", n] in ch["events"], "poll not reached")
            clean(cm)
        elif name == "clock":
            timed, tm, th = run("clock")
            success(timed, b"7\n")
            require(th["waits"] >= 2 and th["now"] == 125000000, "early wake was accepted")
            missing, mm, mh = run("no-clock")
            error(missing)
            require(mh["waits"] == 0 and b"timer required" in decode(missing["stderr_b64"]), "missing clock diagnostic")
            sig = kind == "session"
            cancelled, cm, ch = run("interrupt" if sig else "stop-wait")
            stopped(cancelled, ch, sig)
            require(ch["waits"] == 1 and b"KeyboardInterrupt" in decode(cancelled["stderr_b64"]),
                    "interrupt lost")
            for metric in (cm, mm, tm):
                clean(metric)
        elif name == "pid":
            identified, im, _ = run("pid")
            success(identified, b"431\n")
            clean(im)
        else:
            raise AssertionError(name)
        clean(m)

    def run(self):
        self.case("calibration", self.calibrate)
        for pkg in PACKAGES:
            for test in matrix(pkg):
                self.case(pkg+"-"+test.name, self.parity, pkg, test)
        for label, name, pkg, req, kind in activities():
            self.case(label, self.active, name, pkg, req, kind)


def activities():
    for name, pkg, req in [
        ("transfer", "data", TRANSFER), ("delivery", "language", WRITE),
        ("slow", "data", EDIT), ("dependencies", "build", NESTED),
        ("repeat", "language", REPEAT), ("sparse", "data", SQL),
        ("clock", "language", SLEEP), ("long-sql", "data", LONG_SQL),
        ("loop", "language", request("python3", "-c", "s=0\nfor i in range(10000): s+=i\nprint(s)")),
        ("inputs", "build", NESTED), ("pid", "language", request("python", "-c", "import os; print(os.getpid())")),
    ]:
        if name not in ("inputs", "pid"):
            yield "session-"+name, name, pkg, req, "session"
        if name in ("clock", "long-sql", "loop", "inputs", "pid", "sparse"):
            yield "raw-"+name, name, pkg, req, "raw"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--candidate", default="HEAD")
    parser.add_argument("--raw", nargs="+", choices=PACKAGES, default=[])
    parser.add_argument("--build-only", action="store_true")
    for key in ("point", "native", "original", "script"):
        parser.add_argument("--"+key, type=Path)
    args = parser.parse_args()
    if len(set(args.raw)) != len(args.raw):
        parser.error("duplicate adapter")
    out = private_output(args.out)
    candidate = revision(args.candidate)
    summary = dict(baseline=BASE, candidate=candidate, raw=args.raw, state="unverified")
    report = out/"protocol.json"
    report.write_bytes(wire(summary))
    try:
        binaries = {"old": build(out/"old", BASE, []), "new": build(out/"new", candidate, args.raw)}
        summary["drivers"] = {k: digest(path) for k, path in binaries.items()}
        if args.build_only:
            print("Built both probes. Behavior unverified.")
            return 0
        suite = Suite(out, binaries, args.raw)
        summary["rows"] = suite.rows
        suite.run()
        suite.case("guest-isolation", suite.guest, args.point, args.native, args.original, args.script)
        states = [row["state"] for row in suite.rows]
        summary["counts"] = {k: states.count(k) for k in ("passed", "failed", "unverified")}
        summary["state"] = ("failed" if "failed" in states else
                            "unverified" if "unverified" in states else "passed")
        return {"passed": 0, "failed": 1, "unverified": 2}[summary["state"]]
    finally:
        report.write_text(json.dumps(summary, indent=2))


if __name__ == "__main__":
    raise SystemExit(main())
