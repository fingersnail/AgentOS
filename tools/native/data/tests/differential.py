"""Synthetic host oracles for the isolated data package probe. No recorded inputs."""
from __future__ import annotations

import argparse
import csv
import gzip
import io
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[4]
sys.path.insert(0, str(ROOT / "tests/native-tools"))
from cases import decode, file, parse, request, require
from probe import boot, probe_lease


def reference(guest, tmp, argv, data=b"", files=None):
    """Compare both streams, status, contents, owner modes and deletion."""
    with tempfile.TemporaryDirectory(dir=tmp) as d:
        root = Path(d)
        for name, meta in (files or {}).items():
            path = root / Path(name).name
            path.write_bytes(decode(meta["data_b64"]))
            path.chmod(meta["mode"])
        want = subprocess.run(argv, input=data, capture_output=True, cwd=d,
                              env={"PATH": os.environ["PATH"], "LC_ALL": "C"}, timeout=10)
        after = {"/work/" + p.name: file(p.read_bytes(), p.stat().st_mode & 0o777)
                 for p in root.iterdir() if p.stat().st_mode & 0o400}
        before = {p: v for p, v in (files or {}).items() if v["mode"] & 0o400}
        got = guest(request(*argv, stdin=data, files=files))
        for key, expected in (("stdout_b64", want.stdout), ("stderr_b64", want.stderr)):
            actual = decode(got[key])
            require(actual == expected, f"{argv} {key}: {actual[:120]!r} != {expected[:120]!r}")
        require(got["status"] == want.returncode, f"{argv} status {got['status']} != {want.returncode}")
        require(not got["mkdirs"], f"{argv} unexpected directory")
        require(got["writes"] == {k: v for k, v in after.items() if before.get(k) != v},
                f"{argv} workspace bytes or mode mismatch")
        require(sorted(got["removes"]) == sorted(before.keys() - after.keys()), f"{argv} deletes")
        return decode(got["stdout_b64"])


def text(guest, tmp):
    for rows in [b"red 8\nblue 12\nblue 12\namber 6\n", b"other 3\nred 0\nblue 4"]:
        for argv in (["grep", "-En", "^(blue|amber)"], ["grep", "-v", "red"],
                     ["rg", "-n", "red|blue", "-"], ["grep", "missing"],
                     ["head", "-c", "9"], ["tail", "-2"], ["wc", "-l"],
                     ["sort", "-k2,2nr"], ["uniq", "-c"], ["cut", "-d", " ", "-f2"],
                     ["tr", "a-z", "A-Z"], ["sed", "-n", "1,2p"],
                     ["awk", "-v", "n=3", '$2>n && $1~/[a-z]/ {sum+=$2} END{print sum}'],
                     ["awk", 'BEGIN{OFS=":"}{print NR, toupper($1), $NF}'],
                     ["base64", "-w", "0"], ["jq", "-Rr", 'split(" ")[0]']):
            reference(guest, tmp, argv, rows)
    reference(guest, tmp, ["grep", "-Eo", "a|ab|[|]"], b"ab|aba\n")
    reference(guest, tmp, ["rg", "-o", "a|ab"], b"ab\n")
    reference(guest, tmp, ["rg", "-c", "absent"], b"data\n")
    reference(guest, tmp, ["wc", "-lmL"], b"x\xc3\xa9\tq\n123\r4")
    reference(guest, tmp, ["sort", "-nu"], b"-9007199254740992\n-9007199254740993\n-01.01\n-1.010\n.5\n")
    logs = {"/work/a": file(b"x\nA 10\nA 20\n", 0o640), "/work/b": file(b"A 12\n")}
    data = reference(guest, tmp, ["grep", "-h", "^A", "a", "b"], files=logs)
    for argv in [["awk", "{print $2}"], ["sort", "-n"], ["head", "-2"], ["wc", "-c"]]:
        data = reference(guest, tmp, argv, data)
    reference(guest, tmp, ["sed", "-i", "1s|^x|changed|", "a"], files=logs)
    reference(guest, tmp, ["diff", "-u", "-L", "x", "-L", "y", "a", "b"], files=logs)
    reference(guest, tmp, ["diff", "a", "-"], b"x\nA 11\nA 20", logs)
    reference(guest, tmp, ["grep", "x", "absent"])
    require(os.geteuid() != 0, "need an unprivileged user for access checks")
    reference(guest, tmp, ["grep", "x", "denied"], files={"/work/denied": file(b"x", 0o200)})
    for args in (["head", "-n1"], ["tail", "-n1"], ["wc", "-l"], ["cut", "-d", " ", "-f2"]):
        reference(guest, tmp, [*args, "missing", "b", "denied", "a"],
                  files={**logs, "/work/denied": file(b"secret\n", 0o200)})
    for rows in [b'[{"n":2,"name":"k:a"},{"n":5,"name":"m:b"}]', b'[{"n":0},{"n":7,"name":"t:z"}]']:
        reference(guest, tmp, ["jq", "--indent", "2",
                               '[.[] | select(.n > 1) | {key: (.name | split(":")[0]), n}] | sort_by(.n)'], rows)


def codecs(guest, tmp):
    src = bytes(range(256)) * 3
    binary = gzip.compress(src, mtime=0) + gzip.compress(src[::-1], mtime=0)
    reference(guest, tmp, ["gzip", "-d"], binary)
    made = guest(request("gzip", "-c", stdin=src))
    require(made["status"] == 0 and gzip.decompress(decode(made["stdout_b64"])) == src,
            "generated DEFLATE member")
    require(guest(request("gzip", "-d", stdin=binary[:-1]))["status"] != 0, "truncated gzip")
    source = 'key,note\r\n1,"quote ""here"""\r\n2,"x,y\nz"\r\n'
    records = list(csv.DictReader(io.StringIO(source)))
    result = guest(request("csvjson", stdin=source.encode()))
    require(result["status"] == 0 and json.loads(decode(result["stdout_b64"])) == records, "csvjson")
    result = guest(request("csvcut", "-c", "note", stdin=source.encode()))
    lines = list(csv.reader(io.StringIO(decode(result["stdout_b64"]).decode())))
    require(result["status"] == 0 and lines == [["note"], *[[r["note"]] for r in records]], "csvcut")


def sqlite_shell(guest, tmp):
    ddl = ("CREATE TABLE Four(x); CREATE TABLE t(n); CREATE TABLE se(y);"
           "CREATE INDEX abc ON t(n); CREATE INDEX j ON Four(x);")
    for cmd in (".tables", ".indexes", ".schema fo*", ".schema main.Four"):
        reference(guest, tmp, ["sqlite3", ":memory:", ddl, cmd])
    script = b"WITH w AS (SELECT v, row_number() OVER (ORDER BY v) AS r FROM q) SELECT v FROM w WHERE r=2;\n"
    reference(guest, tmp, ["sqlite3", ":memory:", "CREATE TABLE q(v); INSERT INTO q VALUES(4),(5),(3);",
                           ".read query.sql"], files={"/work/query.sql": file(script, 0o440)})


def sql(guest):
    sql = """CREATE TABLE t(id INTEGER PRIMARY KEY, g TEXT, v INT);
             CREATE INDEX ix ON t(g, v DESC);
             INSERT INTO t VALUES(1,'x',9),(2,'y',2),(3,'x',14);"""
    db = sqlite3.connect(":memory:")
    db.executescript(sql)
    path = "/work/sample.db"
    image = file(db.serialize(), 0o640)
    for q in ["SELECT g,SUM(v) FROM t GROUP BY g ORDER BY g",
              "WITH w AS (SELECT id,row_number() OVER (PARTITION BY g ORDER BY v DESC) AS rn FROM t) "
              "SELECT id FROM w WHERE rn=1 ORDER BY id", "SELECT name FROM sqlite_master WHERE type='index'"]:
        r = guest(request("sqlite3", "sample.db", q, files={path: image}))
        expected = "".join("|".join(map(str, row)) + "\n" for row in db.execute(q)).encode()
        require(not r["writes"] and not r["status"] and decode(r["stdout_b64"]) == expected, q)
    update = "UPDATE t SET v=v+3 WHERE g='x'; BEGIN; DELETE FROM t; ROLLBACK;"
    r = guest(request("sqlite3", "sample.db", stdin=update.encode(), files={path: image}))
    require(r["status"] == 0 and r["writes"][path]["mode"] == 0o640, "update and mode")
    db.executescript(update)
    other = sqlite3.connect(":memory:")
    other.deserialize(decode(r["writes"][path]["data_b64"]))
    require(other.execute("pragma integrity_check").fetchall() == [("ok",)], "integrity")
    query = "select * from t order by id"
    require(list(db.execute(query)) == list(other.execute(query)), "foreign reader after commit")
    r = guest(request("sqlite3", "sample.db", update, files={path: dict(image, mode=0o400)}))
    require(r["status"] != 0 and not r["writes"], "read-only database")
    db.close()
    other.close()


def rdf(guest):
    from rdflib import Graph
    data = """@prefix v: <urn:probe:> .
              v:a a v:Site ; v:id 12 ; v:tag v:b, v:c .
              v:b v:label "ok, blue" . v:c v:label "red" .
              v:d a v:Site ; v:id 3 ; v:tag v:c ."""
    graph = Graph().parse(data=data, format="turtle")
    for key in ["blue", "red", "absent"]:
        q = f"""PREFIX v: <urn:probe:> SELECT ?x ?name WHERE {{
            ?s a v:Site ; v:tag ?t ; v:id ?x .
            ?t v:label ?name .
            FILTER(CONTAINS(STR(?name), "{key}"))
        }} ORDER BY ?x"""
        r = guest(request("sparql", "--results", "csv", q, stdin=data.encode()))
        expected = graph.query(q).serialize(format="csv")
        require(not r["status"] and decode(r["stdout_b64"]) == expected, f"SPARQL {key}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("image", type=Path, help="probe.elf built with --package data")
    args = parser.parse_args()
    tmp = os.environ["TMPDIR"]
    count = 0

    def guest(req):
        nonlocal count
        count += 1
        return parse(boot(args.image.resolve(), json.dumps(req).encode(), 30))

    with probe_lease():
        text(guest, tmp)
        codecs(guest, tmp)
        sqlite_shell(guest, tmp)
        sql(guest)
        rdf(guest)
    print(f"passed {count} data requests in fresh QEMU guests")


if __name__ == "__main__":
    main()
