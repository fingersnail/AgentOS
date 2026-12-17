"""Public differential corpus. None as the native fixture means wire-only."""
from dataclasses import dataclass
import json
import sqlite3

from cases import file, request

MIB = 1 << 20
WIRE = dict(core=2, data=3, language=4, build=3)
ARGV = dict(core=["cat"], data=["base64"], language=["python3", "-c", "print(42)"],
            build=["make"])
MAKE = {"/work/Makefile": file(b"all:\n\t@echo ok\n")}
OUT = dict(core=b"", data=b"", language=b"42\n", build=b"ok\n")
DELTA = {
    "core": request("bash", "-c", "mkdir d && cp x d/y && rm x",
                    files={"/work/x": file(b"\xff\x00")}),
    "data": request("sed", "-i", "s/old/new/", "x", files={"/work/x": file(b"old\n", 0o640)}),
    "language": request("python3", "-c", "open('x','w').write('new')"),
    "build": request("vim", "-Nu", "NONE", "-i", "NONE", "-n", "-es", "-S", "a.vim", "x",
                     files={"/work/a.vim": file(b"%s/old/new/g\nwq\n"),
                            "/work/x": file(b"old\n")}, env={"HOME": "/work"}),
}


def wire(obj):
    return json.dumps(obj, separators=(",", ":"), sort_keys=True).encode()


@dataclass
class Probe:
    name: str
    body: bytes
    native: dict | None
    rule: str = "match"
    projection: str = ""


def matrix(pkg):
    r = request(*ARGV[pkg], files=MAKE if pkg == "build" else {})
    yield Probe("default", wire(r), r, "ok")
    yield Probe("delta", wire(DELTA[pkg]), DELTA[pkg], "delta")
    for name, obj, rule in [
        ("version-zero", dict(r, v=0), "error"), ("version-two", dict(r, v=2), "error"),
        ("empty", dict(r, argv=[]), "error"),
        ("other-owner", request("not-an-owner"), "none"),
        ("alias", dict(r, argv=["/bin/"+r["argv"][0], *r["argv"][1:]]), "match"),
        ("traversal", dict(r, cwd="/work/../other"), "error"),
        ("relative", dict(r, cwd="work"), "error"),
        ("mode", dict(r, files={**r["files"], "/work/z": file(b"x", 0xffff)}), "error"),
        ("binary", request(*r["argv"], stdin=b"\xff\xfe\x00\x80",
                           files={**r["files"], "/work/b": file(b"\x80\x00")}), "binary"),
    ]:
        yield Probe(name, wire(obj), obj, rule)
    # Exercise a real read against the exact same mode in both paths.
    read = dict(core=["cat", "x"], data=["base64", "x"],
                language=["python3", "-c", "print(open('x').read())"], build=["make", "-f", "x"])
    for mode in (0o000, 0o400):
        f = file(b"all:\n\t@echo ok\n" if pkg == "build" else b"bytes", mode)
        obj = request(*read[pkg], files={"/work/x": f})
        yield Probe("read-%03o" % mode, wire(obj), obj, "deny" if not mode else "read")
    for mode in (0o555, 0o755):
        obj = dict(DELTA[pkg], dirs={"/work": mode})
        yield Probe(f"parent-{mode:o}", wire(obj), obj)
    for key in r:
        obj = {k: v for k, v in r.items() if k != key}
        if key in ("v", "argv", "cwd"):
            yield Probe("missing-"+key, wire(obj), None, "error", "required wire field")
        else:
            projected = dict(obj, **{key: "" if key == "stdin_b64" else {}})
            yield Probe("missing-"+key, wire(obj), projected, "match",
                        "build requires explicit field" if pkg == "build" else "")
    full = dict(r, files={**r["files"], "/work/z": file(b"x")})
    for name, obj in [
        ("unknown", dict(full, extra=True)),
        ("file-unknown", dict(full, files={**full["files"], "/work/z": dict(file(b"x"), extra=0)})),
    ]:
        yield Probe(name, wire(obj), full, "match", "data rejects extension" if pkg == "data" else "")
    for name, body in [
        ("utf8", b'{"argv":["\xff"]}'), ("bad-b64", wire(dict(r, stdin_b64="AA?="))),
        ("duplicate", b'{"v":1,'+wire(r)[1:]), ("version-overflow", wire(dict(r, v=256))),
        ("missing-mode", wire(dict(r, files={"/work/x": {"data_b64": ""}}))),
    ]:
        yield Probe(name, body, None, "error", "not representable by NativeRequest")
    for count in (1023, 1024, 1025):
        args = dict(core=["true"], data=["tr", "a", "b"], language=ARGV["language"],
                    build=["make", "all"])[pkg]
        obj = dict(r, argv=args+["x"]*(count-len(args)))
        yield Probe(f"argc-{count}", wire(obj), obj)
    for offset in (-1, 0, 1):
        size = WIRE[pkg]*MIB + offset
        yield Probe(f"wire-{size}", wire(r).ljust(size), r, "error" if offset > 0 else "ok",
                    "transport limit only" if offset > 0 else "")
        bound = (2 if pkg == "language" else 1)*MIB + offset
        # Keep recipe bytes inside build's cumulative input budget.
        obj = request(*r["argv"], files=r["files"], stdin=b"a"*(bound - (len(b"all:\n\t@echo ok\n") if pkg == "build" else 0)))
        yield Probe(f"decoded-{bound}", wire(obj), obj)


def database(path):
    # An immutable cold tail much larger than the permitted workspace view.
    with sqlite3.connect(path) as db:
        db.executescript("""
            PRAGMA page_size=4096;
            CREATE TABLE t(id INTEGER PRIMARY KEY);
            INSERT INTO t VALUES(42);
            CREATE TABLE cold(b BLOB);
            INSERT INTO cold VALUES(zeroblob(8388608));
        """)
    db.close()
    path.chmod(0o400)


NESTED = request("make", "all", files={
    "/work/Makefile": file(b"all: mid\n\t@echo done\nmid: leaf\n\t@echo stage\n"),
    "/work/leaf": file(b"seed"), "/work/unrelated": file(b"cold"*65536)})
SLEEP = request("python3", "-c", "import asyncio\nasync def f():\n    await asyncio.sleep(0.125)\n    print(7)\nasyncio.run(f())")
WRITE = request("python3", "-c", "open('a','w').write('1'); open('b','w').write('2')")
SQL = request("sqlite3", "catalog", "select id from t")
LONG_SQL = request("sqlite3", ":memory:",
                   "WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<900) "
                   "SELECT sum(a.x*b.x) FROM n a,n b")
EDIT = request("sed", "-i", "s/a/b/", "x", files={"/work/x": file(b"a\n")})
REPEAT = request("bash", "-c", "python -c 'print(1)'; python3 -c 'print(2)'; python -c 'print(3)'")
TRANSFER = request("sed", "-i", "s/^a/b/", "x", files={
    "/work/x": file(b"a\n"*16384), "/work/unrelated": file(b"cold"*65536)})
