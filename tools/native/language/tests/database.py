"""Compare interleaved SQLite cursors and visible commits in CPython and QEMU."""
import base64
import json
from pathlib import Path
import sqlite3
import sys

from differential import exercise
from isolation import probe_lease
from probe import boot


def dataset(count):
    db = sqlite3.connect(":memory:")
    db.execute("create table t(id integer primary key, payload text)")
    db.executemany("insert into t values (?,?)",
                   ((n, str(n).zfill(72)) for n in range(1, count+1)))
    db.commit()
    image = db.serialize()
    db.close()
    return image


def commits(image, original, fail):
    script = """import sqlite3
db=sqlite3.connect("test.db")
with db as conn:
    conn.execute("insert into t values(0,?)",("new",))
try:
    with db:
        db.execute("delete from t where id=2")
        db.execute("insert into t values(0,'duplicate')")
except Exception:
    print(db.execute("select count(*) from t").fetchone())
db.execute("delete from t where id=1")
""" + ("raise ValueError('stop')" if fail else "db.rollback()\ndb.close()")
    req = dict(v=1, argv=["python3", "-c", script], cwd="/app",
               files={"/app/test.db": dict(mode=0o640, data_b64=base64.b64encode(original).decode())})
    result = json.loads(boot(image, json.dumps(req).encode(), 20))
    assert result["status"] == int(fail), base64.b64decode(result["stderr_b64"])
    assert (b"ValueError" in base64.b64decode(result["stderr_b64"])) == fail
    assert set(result["writes"]) == {"/app/test.db"}
    delta = result["writes"]["/app/test.db"]
    assert delta["mode"] == 0o640
    actual = sqlite3.connect(":memory:")
    actual.deserialize(base64.b64decode(delta["data_b64"], validate=True))
    assert actual.execute("pragma integrity_check").fetchall() == [("ok",)]
    reference = sqlite3.connect(":memory:")
    reference.deserialize(original)
    with reference:
        reference.execute("insert into t values(0,?)", ("new",))
    query = "select id,payload from t order by id"
    assert actual.execute(query).fetchall() == reference.execute(query).fetchall()
    assert base64.b64decode(result["stdout_b64"]) == (str(reference.execute(
        "select count(*) from t").fetchone()) + "\n").encode()
    actual.close()
    reference.close()


def main(image):
    with probe_lease():
        for count in (9, 12000):
            original = dataset(count)
            exercise(image, ["-c", """import sqlite3
db=sqlite3.connect("test.db")
a=db.execute("select id,payload from t order by id")
b=db.cursor()
b.execute("select id,payload from t order by id desc")
print(a.fetchmany(2),b.fetchone(),a.fetchone(),b.fetchmany())
a.close()
print(len(b.fetchall()),b.fetchone())
db.close()
"""], {"test.db": (0o600, original)})
        small = dataset(40)
        for fail in (False, True):
            commits(image, small, fail)
        exercise(image, ["-c", """import sqlite3
db=sqlite3.connect("test.db")
c=db.execute("select id from t")
db.close()
c.fetchone()
"""], {"test.db": (0o600, small)}, failure=b"ProgrammingError")
    print("5 SQLite guest cases passed")


if __name__ == "__main__":
    main(Path(sys.argv[1]))
