use super::*;
use serde_json::{Value, json};
fn request(args: &[&str]) -> Value {
    json!({"v":1,"cwd":"/app","argv":args})
}
fn wire(req: Value) -> Value {
    let reply = invoke(&serde_json::to_vec(&req).unwrap()).unwrap();
    serde_json::from_slice(&reply).unwrap()
}
fn run(code: &str) -> Value {
    wire(request(&["python3", "-c", code]))
}
fn stream(res: &Value, key: &str) -> String {
    String::from_utf8(decode(res[key].as_str().unwrap()).unwrap()).unwrap()
}
fn success(code: &str) -> String {
    let res = run(code);
    assert_eq!(res["status"], 0, "{}", stream(&res, "stderr_b64"));
    stream(&res, "stdout_b64")
}
#[test]
fn wire_and_ownership() {
    assert!(invoke(br#"{"v":1,"cwd":"/","argv":["other"]}"#).is_none());
    let mut req = request(&["python", "-"]);
    req["stdin_b64"] = "xxx".into();
    assert_ne!(wire(req)["status"], 0);
    assert_ne!(run("from nonexistent import something")["status"], 0);
    assert_ne!(wire(request(&["pip", "install", "absent"]))["status"], 0);
}
#[test]
fn dynamic_input_and_scopes() {
    let mut req = request(&[
        "python3",
        "-c",
        "import sys\nprint([i**2 for i in range(int(sys.argv[1])) if i % 2],input())",
        "7",
    ]);
    req["stdin_b64"] = B64.encode(b"new\n").into();
    assert_eq!(stream(&wire(req), "stdout_b64"), "[1, 9, 25] new\n");
    assert_eq!(
        success(
            "def f(x):\n def g(y=3):\n  return x+y\n return g\nh=f(4)\nprint(h(),h(7),0<2<3,3<2<4)"
        ),
        "7 11 True False\n"
    )
}
#[test]
fn exceptions_and_deltas() {
    let mut r = request(&["python3", "-B", "main.py"]);
    r["files"] = json!({"/app/main.py":{"mode":256,"data_b64":B64.encode("from words import tag\ntry:\n with open('bad','w') as f: f.write('no')\nexcept PermissionError:\n with open('out','w') as f: f.write(tag)\nfinally:\n print('end')\nraise ValueError('boom')")},"/app/words.py":{"mode":420,"data_b64":B64.encode("tag='ready'")},"/app/bad":{"mode":292,"data_b64":""}});
    let v = wire(r);
    assert_eq!(v["status"], 1);
    assert_eq!(
        v["writes"],
        json!({"/app/out":{"mode":420,"data_b64":B64.encode("ready")}})
    );
    assert_eq!(stream(&v, "stdout_b64"), "end\n");
    assert!(stream(&v, "stderr_b64").contains("ValueError: boom"))
}
#[test]
fn permissions_and_limits() {
    let mut r = request(&["python3", "-c", "print(open('/private/input').read())"]);
    r["files"] = json!({"/private/input":{"mode":420,"data_b64":"YQ=="}});
    r["dirs"] = json!({"/private":384});
    assert!(stream(&wire(r), "stderr_b64").contains("PermissionError"));
    for code in [
        "open('/absent/out','w')",
        "print('x' * 4000000)",
        "print(2**500)",
        "print(10//0)",
        "import missing",
        "print([1,2][::0])",
        "print(1,",
        "import numpy as x; x.empty(9000000)",
    ] {
        let r = run(code);
        assert_ne!(r["status"], 0);
        assert_eq!(r["writes"], json!({}))
    }
}
#[test]
fn workspace_modes_check_entry_type_before_running_code() {
    for (file, dir, diagnostic) in [
        (0o1644, 0o755, "invalid file"),
        (0o2644, 0o755, "invalid file"),
        (0o4644, 0o755, "invalid file"),
        (0o644, 0o1775, "invalid directory"),
        (0o644, 0o3775, "invalid directory"),
        (0o644, 0o4775, "invalid directory"),
    ] {
        let mut r = request(&[
            "python",
            "-c",
            "print(open('in').read()); open('out','w').close()",
        ]);
        r["dirs"] = json!({"/app":dir});
        r["files"] = json!({"/app/in":{"mode":file,"data_b64":"YQ=="}});
        let reply = wire(r);
        assert_eq!(reply["status"], 1, "{file:o}/{dir:o} {reply}");
        assert_eq!(stream(&reply, "stderr_b64").trim(), diagnostic);
        assert_eq!(reply["stdout_b64"], "");
        assert_eq!(reply["writes"], json!({}));
        assert_eq!(reply["mkdirs"], json!({}));
        assert_eq!(reply["removes"], json!([]));
    }
}
#[test]
fn workspace_modes_inherit_only_on_new_directories() {
    let mut r = request(&[
        "python",
        "-c",
        "import os\nos.makedirs('pkg/sub',0o700)\nopen('pkg/sub/data','w').close()\nos.mkdir('existing/leaf')",
    ]);
    r["dirs"] = json!({"/app":0o2775, "/app/existing":0o755});
    let reply = wire(r.clone());
    assert_eq!(reply["status"], 0, "{reply}");
    assert_eq!(
        reply["mkdirs"],
        json!({"/app/pkg":0o2755, "/app/pkg/sub":0o2700, "/app/existing/leaf":0o755})
    );
    assert_eq!(reply["writes"]["/app/pkg/sub/data"]["mode"], 0o644);
    for parent in [0o2577, 0o2677] {
        r["dirs"]["/app"] = parent.into();
        let reply = wire(r.clone());
        assert!(stream(&reply, "stderr_b64").starts_with("PermissionError"));
        assert_eq!(reply["writes"], json!({}));
        assert_eq!(reply["mkdirs"], json!({}));
    }
}
#[test]
fn workspace_modes_reject_unrepresentable_chmod() {
    let mut r = request(&[
        "python",
        "-c",
        "import os\nos.mkdir('tmp')\nos.chmod('tmp',0o2750)\nos.chmod('tmp',0o700)",
    ]);
    r["dirs"] = json!({"/app":0o2775});
    let reply = wire(r);
    assert_eq!(reply["status"], 1);
    assert!(stream(&reply, "stderr_b64").starts_with("NotImplementedError"));
    assert_eq!(reply["mkdirs"], json!({"/app/tmp":0o2750}));
}
#[test]
fn workspace_modes_recreate_with_effective_permissions() {
    let mut r = request(&[
        "python3",
        "-c",
        "import os\nos.rmdir('old/sub')\nos.rmdir('old')\nos.makedirs('old/sub',0o750)",
    ]);
    r["dirs"] = json!({"/app":0o2775, "/app/old":0o2755, "/app/old/sub":0o2750});
    let reply = wire(r.clone());
    assert_eq!(reply["status"], 0, "{reply}");
    assert_eq!(reply["removes"], json!([]));
    assert_eq!(reply["mkdirs"], json!({}));
    r["dirs"]["/app/old/sub"] = 0o750.into();
    assert!(stream(&wire(r), "stderr_b64").starts_with("NotImplementedError"));
}
#[test]
fn cooperative_cancel() {
    let r = request(&["python3", "-c", "print('go')\nwhile True:\n pass"]);
    let ticks = core::cell::Cell::new(0);
    let r = invoke_with_cancel(&serde_json::to_vec(&r).unwrap(), &|| {
        ticks.set(ticks.get() + 1);
        ticks.get() > 60
    })
    .unwrap();
    let value: Value = serde_json::from_slice(&r).unwrap();
    assert_eq!(value["status"], 130);
    assert_eq!(stream(&value, "stdout_b64"), "go\n")
}
#[test]
fn numerical_ops_and_saved_payload() {
    let src = "import numpy as np\nJ=np.array([[0.,2.],[3.,1.]])\nb=np.array([6.,9.])\nx=np.linalg.solve(J,b)\ny=np.empty(9,dtype=np.float64)\ny[:3]=x[0]\ny[3:]=x[1]\nprint(y.size, y.sum(), np.linalg.norm(x,ord=np.inf))\nnp.save('weights',y/y.sum())";
    let r = run(src);
    assert_eq!(stream(&r, "stdout_b64"), "9 24.0 3.0\n");
    let b = decode(
        r["writes"]["/app/weights.npy"]["data_b64"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(&b[..8], b"\x93NUMPY\x01\x00");
    assert_eq!(b.len(), 128 + 9 * 8);
    assert_eq!(&b[128..136], &(2.0f64 / 24.0).to_le_bytes());
    assert_eq!(&b[192..], &(3.0f64 / 24.0).to_le_bytes())
}

#[test]
fn dates_join_and_missing_values() {
    assert_eq!(
        success(
            r#"
import pandas as pd
hi = pd.DataFrame({'day':['2024-02-29','2024-03-01'], 'hi':[14,15]})
lo = pd.DataFrame({'date':['02/29/2024 13:04:22','02/29/2024 00:00:01'], 'lo':[9,7]})
hi['day'] = pd.to_datetime(hi['day'], format='%Y-%m-%d')
lo['date'] = pd.to_datetime(lo['date'].str.replace('/','-'), format='%m-%d-%Y %H:%M:%S').dt.normalize()
df = hi.merge(lo.rename(columns={'date':'day'}), on=['day'], how='inner')
df['difference'] = df['hi'] - df['lo']
print(df.difference.mean())
"#
        ),
        "6.0\n"
    );
    assert_ne!(
        run("import pandas as pd; print(pd.to_datetime('2023-02-29'))")["status"],
        0
    )
}
#[test]
fn round_trip_parquet_and_truncation() {
    use crate::data::Frame;
    use V::*;
    let f = Frame {
        cols: vec!["n".into(), "tag".into(), "ok".into()],
        rows: vec![
            vec![I(-1), V::text("咖啡"), B(false)],
            vec![I(9), Nil, B(true)],
        ],
    };
    let bytes = parquet::write(
        &f,
        &vec![
            ("n".into(), 2, false),
            ("tag".into(), 6, true),
            ("ok".into(), 0, false),
        ],
    )
    .unwrap();
    let (result, layout) = parquet::read(&bytes).unwrap();
    assert_eq!(layout.fields[0], ("n".into(), 2, false));
    assert_eq!(layout.fields[1], ("tag".into(), 6, true));
    assert_eq!(
        parquet::arrow_schema(&layout.fields).unwrap(),
        "n: int64 not null\ntag: string\nok: bool not null"
    );
    assert!(
        layout
            .render()
            .unwrap()
            .contains("optional binary field_id=-1 tag (String)")
    );
    assert_eq!(result.cols, f.cols);
    assert_eq!(result.rows, f.rows);
    for i in 0..bytes.len() {
        assert!(parquet::read(&bytes[..i]).is_err())
    }
}
#[test]
fn json_csv_and_base64() {
    assert_eq!(
        success(
            r#"
import csv, json, base64
with open('rows','w') as f:
    f.write('name,amount\n"oak, red",7\nash,5\n')
with open('rows') as f:
    rows = list(csv.DictReader(f))
x = {r['name']:int(r['amount']) for r in rows}
print(json.loads(json.dumps(x))['oak, red'])
print(base64.b64decode('AQI='))
"#
        ),
        "7\nb'\\x01\\x02'\n"
    )
}

#[test]
fn owned_interactive_cells_preserve_state_and_report_only_changes() {
    let req = serde_json::to_vec(&request(&["python3"])).unwrap();
    let mut repl = Interpreter::new(&req, &|| false, None).unwrap();
    let mut other = Interpreter::new(&req, &|| false, None).unwrap();
    let cell = |r: &mut Interpreter, s: &str, b: &[u8]| -> Value {
        serde_json::from_slice(&r.execute(s, b)).unwrap()
    };
    let a = cell(
        &mut repl,
        "tag=input()\ndef name(x): return tag+x\nwith open('memo','w') as f: f.write(name('!'))\nname('?')",
        b"blue\n",
    );
    assert_eq!(stream(&a, "stdout_b64"), "'blue?'\n");
    assert_eq!(a["writes"]["/app/memo"]["mode"], 420);
    assert_eq!(cell(&mut repl, "1 / 0", b"")["status"], 1);
    let b = cell(
        &mut repl,
        "print(_,open('memo').read(),name(input()))",
        b"2\n",
    );
    assert_eq!(b["writes"], json!({}));
    assert_eq!(stream(&b, "stdout_b64"), "blue? blue! blue2\n");
    assert_eq!(cell(&mut other, "print(tag)", b"")["status"], 1);
    assert_eq!(cell(&mut repl, "import sys; sys.exit(3)", b"")["status"], 3);
    assert!(repl.is_closed());
    assert_eq!(cell(&mut repl, "2", b"")["status"], 1);
}

#[test]
fn coroutine_order_cleanup_and_absent_timer() {
    let code = r#"import asyncio
async def child(gate):
    try:
        print('entered')
        await gate.wait()
    finally:
        await asyncio.sleep(0)
        print('released')
async def main():
    t=asyncio.create_task(child(asyncio.Event()))
    await asyncio.sleep(0)
    print(t.cancel())
    try:
        await t
    except asyncio.CancelledError:
        print('cancelled',t.done(),t.cancelled())
asyncio.run(main())"#;
    assert_eq!(
        success(code),
        "entered\nTrue\nreleased\ncancelled True True\n"
    );
    let missing = run("import asyncio\nasync def f(): await asyncio.sleep(1)\nasyncio.run(f())");
    assert_eq!(missing["status"], 1);
    assert!(stream(&missing, "stderr_b64").contains("timer required"));
    assert_ne!(
        run("import asyncio\nasync def f(): await asyncio.Event().wait()\nasyncio.run(f())")["status"],
        0
    );
}
#[test]
fn cancelled_gather_exposes_first_failure_before_sibling_cleanup() {
    let code = r#"import asyncio
async def hold(i,limit):
    async with limit:
        started.append(i)
        try:
            await asyncio.Event().wait()
        finally:
            entered.append(i)
            try:
                await finish.wait()
                closed.append(i)
            except asyncio.CancelledError:
                cut.append(i)
                raise
async def group(n,k,again):
    lock=asyncio.Semaphore(k)
    jobs=[asyncio.create_task(hold(i,lock)) for i in range(n)]
    try:
        await asyncio.gather(*jobs)
    except asyncio.CancelledError:
        print('observed',started,entered,closed)
        if again:
            for j in jobs:
                j.cancel()
        finish.set()
        await asyncio.gather(*jobs,return_exceptions=True)
        raise
async def run(n,k,again):
    task=asyncio.create_task(group(n,k,again))
    await asyncio.sleep(0)
    await asyncio.sleep(0)
    task.cancel()
    try:
        await task
    except asyncio.CancelledError:
        print('ended',closed,cut)
for again in (True,False):
    started=[]
    entered=[]
    closed=[]
    cut=[]
    finish=asyncio.Event()
    asyncio.run(run(4,2,again))"#;
    assert_eq!(
        success(code),
        "observed [0, 1] [0, 1] []\nended [] [0, 1]\nobserved [0, 1] [0, 1] []\nended [0, 1] []\n"
    );
}

#[test]
fn gather_notifies_after_ready_cleanup_and_shares_its_exception() {
    let code = r#"import asyncio, signal

async def interrupt():
    await asyncio.sleep(0)
    signal.raise_signal(signal.SIGINT)

async def blocked():
    await asyncio.Event().wait()

async def worker():
    try:
        await asyncio.Event().wait()
    finally:
        await asyncio.sleep(0)
        print("released")
        raise ValueError("late")

async def main():
    asyncio.create_task(interrupt())
    job=asyncio.create_task(worker())
    group=asyncio.gather(job,blocked())
    for i in range(2):
        try:
            await group
        except asyncio.CancelledError:
            print("cancelled",job.done())
        except ValueError:
            print("wrong error")

asyncio.run(main())"#;
    assert_eq!(success(code), "released\ncancelled True\ncancelled True\n");
}

#[test]
fn gather_retains_completion_order_and_waits_when_collecting_exceptions() {
    let code = r#"import asyncio

async def fail(n):
    if n == 0:
        await asyncio.sleep(0)
    raise ValueError(n)

async def slow():
    try:
        await asyncio.Event().wait()
    finally:
        await asyncio.sleep(0)
        print("cleanup")
        raise ValueError("cleanup")

async def collect():
    try:
        await asyncio.gather(slow(),return_exceptions=True)
    except asyncio.CancelledError:
        print("cancelled")

async def main():
    later=asyncio.create_task(fail(0))
    first=asyncio.create_task(fail(1))
    group=asyncio.gather(later,first)
    for _ in range(3):
        await asyncio.sleep(0)
    try:
        await group
    except ValueError as e:
        print(str(e))
    errors=await asyncio.gather(later,first,first,return_exceptions=True)
    print([str(e) for e in errors])
    t=asyncio.create_task(collect())
    await asyncio.sleep(0)
    await asyncio.sleep(0)
    t.cancel()
    await t

asyncio.run(main())"#;
    assert_eq!(success(code), "1\n['0', '1', '1']\ncleanup\ncancelled\n");
}

#[test]
fn deadlines_across_semaphores_and_external_cancellation() {
    use core::cell::Cell;
    struct TestClock(Cell<u64>);
    impl Timer for TestClock {
        fn now_ns(&self) -> u64 {
            self.0.get()
        }
        fn wait_until_ns(&self, n: u64) {
            self.0.set(n)
        }
    }
    let code = r#"import asyncio
async def worker(i,s):
    async with s:
        try:
            await asyncio.sleep(0.125)
            return i*2
        finally:
            print(i)
async def main():
    s=asyncio.Semaphore(2)
    jobs=[asyncio.create_task(worker(i,s)) for i in range(5)]
    values=await asyncio.gather(*jobs)
    print(values)
asyncio.run(main())"#;
    let c = TestClock(Cell::new(0));
    let data = serde_json::to_vec(&request(&["python3", "-c", code])).unwrap();
    let execute = |cancel: &dyn Fn() -> bool| -> Value {
        serde_json::from_slice(&invoke_timed(&data, cancel, Some(&c)).unwrap()).unwrap()
    };
    let a = execute(&|| false);
    assert_eq!(a["status"], 0, "{}", stream(&a, "stderr_b64"));
    assert_eq!(stream(&a, "stdout_b64"), "0\n1\n2\n3\n4\n[0, 2, 4, 6, 8]\n");
    assert_eq!(c.now_ns(), 375000000);
    c.0.set(0);
    let b = execute(&|| c.now_ns() > 25000000);
    assert_eq!(b["status"], 130);
    assert_eq!(stream(&b, "stdout_b64"), "0\n1\n");
}

#[test]
fn image_limits_and_channel_values() {
    let image=decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=").unwrap();
    let mut r = request(&[
        "python3",
        "-c",
        "from PIL import Image\nim=Image.open('x.png').convert('RGB')\nprint(im.size, im.getpixel((0,0)))",
    ]);
    r["files"] = json!({"/app/x.png":{"mode":256,"data_b64":B64.encode(&image)}});
    assert_eq!(stream(&wire(r.clone()), "stdout_b64"), "(1, 1) (0, 0, 0)\n");
    for n in [0, 8, 34, image.len() - 1] {
        r["files"]["/app/x.png"]["data_b64"] = B64.encode(&image[..n]).into();
        assert_eq!(wire(r.clone())["status"], 1)
    }
    assert_eq!(
        success(
            "import numpy as np\ny,x=np.ogrid[:4,:5]\na=(x-1)**2+(y-2)**2 <= 1\nprint(a.sum(),a.sum(axis=0).tolist())"
        ),
        "5 [1, 3, 1, 0, 0]\n"
    );
    assert_ne!(
        run("import numpy as np\nx,y=np.ogrid[:9999999,:2]")["status"],
        0
    )
}
#[test]
fn wheel_failures_are_atomic() {
    for spec in [
        "example-1-cp312-cp312-manylinux.whl",
        "example-1-py3-none-any.whl",
    ] {
        let mut r = request(&["python", "-m", "pip", "install", spec]);
        r["files"] = json!({format!("/app/{spec}"):{"mode":420,"data_b64":B64.encode([0u8;32])}});
        let o = wire(r);
        assert_eq!(o["status"], 1);
        assert_eq!(o["writes"], json!({}));
        assert_eq!(o["mkdirs"], json!({}))
    }
    let mut fs = Fs::default();
    fs.init(NativeRequest {
        v: 1,
        cwd: "/app".into(),
        ..Default::default()
    })
    .unwrap();
    let files = BTreeMap::from([("foo".into(), vec![]), ("foo/pkg.py".into(), vec![])]);
    assert!(fs.install("/app/libs", files, None).is_err());
    assert!(fs.dirty.is_empty() && fs.new_dirs.is_empty())
}

#[test]
fn bounded_library_calls() {
    assert_eq!(
        success("import re\nprint(re.findall(r'(?<=X)[0-9]+','X44 X5 Y7'))"),
        "['44', '5']\n"
    );
    assert_eq!(
        success("import hashlib\nprint(hashlib.sha256(b'abc').hexdigest())"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad\n"
    );
    assert_eq!(
        success(
            "import sqlite3\nd=sqlite3.connect(':memory:')\nprint(d.execute('select ? + 7',(3,)).fetchone())"
        ),
        "(10,)\n"
    );
    for src in [
        "import re; re.compile('(')",
        "import sqlite3; sqlite3.connect(':memory:').execute('select * from nonexistent')",
        "import hashlib; hashlib.pbkdf2_hmac('sha256',b'k',b's',0)",
        "import hashlib; hashlib.pbkdf2_hmac('sha256',b'k',b's',1000001)",
    ] {
        assert_ne!(run(src)["status"], 0)
    }
}

#[test]
fn sequence_order_and_reduced_fractions() {
    assert_eq!(
        success("print(sorted([(1,4),(0,9),(1,3),(1,)]))\nprint([2,1] < [2,3])"),
        "[(0, 9), (1,), (1, 3), (1, 4)]\nTrue\n"
    );
    assert_eq!(
        success("from fractions import Fraction as F\nprint(F(2,-4)+F('3/5'),F(7,9)*F(3,2))"),
        "1/10 7/6\n"
    );
    for code in [
        "sorted([(1,), (None,)])",
        "a=[];b=[];a.append(a);b.append(b);a<b",
        "from fractions import Fraction; Fraction(5,0)",
        "0.0**-2",
    ] {
        assert_ne!(run(code)["status"], 0, "{code}");
    }
}
#[test]
fn datetime_replacement_is_checked() {
    assert_eq!(
        success(
            "from datetime import datetime, timedelta\nd=datetime(2024,3,1)-timedelta(seconds=1)\nprint(d.year,d.month,d.day,d.hour,d.weekday())"
        ),
        "2024 2 29 23 3\n"
    );
    assert_ne!(
        run("from datetime import datetime;datetime(2024,2,29).replace(year=2100)")["status"],
        0
    );
}

#[test]
fn sparse_tree_creation_and_deletion() {
    let mut req = request(&[
        "python3",
        "-c",
        "from pathlib import Path\nimport shutil,os\np=Path('new/test')\np.mkdir(0o750,parents=True)\nf=p/'answer.txt'\nf.write_text('violet')\nos.chmod(f,0o640)\nshutil.rmtree('old')\nprint(f.name,f.stem,f.suffix,f.parent)",
    ]);
    req["files"] = json!({"/app/old/sub/a":{"mode":420,"data_b64":"eA=="}, "/app/old-file":{"mode":420,"data_b64":"YQ=="}});
    let r = wire(req);
    assert_eq!(r["status"], 0, "{}", stream(&r, "stderr_b64"));
    assert_eq!(
        r["removes"],
        json!(["/app/old/sub/a", "/app/old/sub", "/app/old"])
    );
    assert_eq!(r["mkdirs"], json!({"/app/new":493,"/app/new/test":488}));
    assert_eq!(r["writes"]["/app/new/test/answer.txt"]["mode"], 0o640);
    assert_eq!(
        stream(&r, "stdout_b64"),
        "answer.txt answer .txt new/test\n"
    );
    let r = run("import os,shutil\nos.mkdir('x')\nopen('x/a','w').close()\nshutil.rmtree('x')");
    assert_eq!(r["status"], 0);
    assert_eq!(r["removes"], json!([]));
    assert_eq!(r["mkdirs"], json!({}));
    assert_eq!(r["writes"], json!({}));
}
#[test]
fn decimal_and_mapping_order() {
    assert_eq!(
        success(
            r#"from decimal import Decimal as D, ROUND_HALF_UP
print((D(1)/D(8)).quantize(D('0.01')),D('-0.125').quantize(D('0.01'),rounding=ROUND_HALF_UP))
import json
print(json.dumps(json.loads('{"z":3,"a":4,"z":5}'),separators=(',',':')))"#
        ),
        "0.12 -0.13\n{\"z\":5,\"a\":4}\n"
    );
    assert_ne!(
        run("from decimal import Decimal;Decimal(3)/Decimal(0)")["status"],
        0
    );
}

#[test]
fn reuse_does_not_break_closures_or_retain_dead_call_frames() {
    let f = Fs::default();
    let mut vm = Vm::new(f, &|| false);
    let p = "def keep(x):\n    return lambda y: x+y\ndef increment(x):\n    return x+1\nsaved=keep(40)\nfor i in range(200):\n    increment(i)\n    [z for z in [i]]\nprint(saved(2))\n";
    assert_eq!(
        vm.main(command(&["python".into(), "-c".into(), p.into()]).unwrap())
            .unwrap(),
        0
    );
    assert_eq!(vm.fs.out, b"42\n");
    assert_eq!(vm.scopes.len(), 2);
}
#[test]
fn membership_compares_nested_tuple_values_and_cache_respects_flags() {
    assert_eq!(
        success(
            "s=set()\nfor i in range(500):\n    s.add(((1,2),3))\nprint(len(s),((1,2),3) in s,((0,2),3) in s)"
        ),
        "1 True False\n"
    );
    let r = success(
        "import re\nfor i in range(400):\n    assert re.findall('x','Xx')==['x']\n    assert re.findall('x','Xx',re.I)==['X','x']\nprint(i)",
    );
    assert_eq!(r, "399\n");
}
#[test]
fn random_streams_are_session_local_and_reseedable() {
    let r = "import random\nrandom.seed(42)\nprint(random.random())\nrandom.seed(-42)\nprint(random.random())";
    assert_eq!(success(r), "0.6394267984578837\n0.6394267984578837\n");
    assert!(
        stream(&run("import random; random.random()"), "stderr_b64")
            .contains("NotImplementedError")
    );
}
#[test]
fn binary_sizes_and_search_ranges() {
    assert_eq!(
        success(
            "import struct, binascii\nx=struct.pack('>i2xH',-2,259)\nprint(binascii.hexlify(x).decode(),struct.unpack('<2h', x[4:]))\nz=b'aaaabaaabaa'\nprint(z.find(b'aaab'),z.find(b'aaab',2),z.find(b'aaab',2,8),z.find(b'',12))"
        ),
        "fffffffe00000103 (0, 769)\n1 5 -1 -1\n"
    );
    assert_ne!(run("import struct; struct.pack('<B',-1)")["status"], 0);
}
#[test]
fn singular_solve_uses_imported_error_and_minimum_norm_fit() {
    let src = r#"import numpy as numeric
from numpy.linalg import LinAlgError as Singular
a=numeric.array([[1.,2.],[2.,4.]])
b=numeric.array([3.,6.])
try:
    numeric.linalg.solve(a,b)
except numeric.linalg.LinAlgError:
    x,r,k,s=numeric.linalg.lstsq(a,b,rcond=None)
    assert abs(x[0]-0.6)<1e-12
    assert abs(x[1]-1.2)<1e-12
    print(k,r.tolist(),abs(s[0]-5.)<1e-12)
try:
    numeric.linalg.solve(a,b)
except Singular:
    print('caught')
"#;
    assert_eq!(success(src), "1 [] True\ncaught\n");
}
#[test]
fn fit_rejects_nonfinite_input_and_observes_interruption() {
    assert!(least_squares::fit(&[f64::INFINITY], 1, &[3.], None, || Ok(())).is_err());
    assert!(
        matches!(least_squares::fit(&[2.,3.,4.,5.],2,&[1.,2.],None,||Err("KeyboardInterrupt".into())), Err(Exception::Error(e)) if e=="KeyboardInterrupt")
    );
    let bad = "import numpy as np\nnp.linalg.lstsq(np.eye(66),np.ones(66))";
    assert!(stream(&run(bad), "stderr_b64").contains("MemoryError"));
}
#[test]
fn npy_read_is_literal_only_and_checks_payload_before_use() {
    let a = success(
        "import numpy as np\nnp.save('a',np.array([[2.,-3.],[4.,5.]]))\nprint(np.load('a.npy', allow_pickle=False).tolist())",
    );
    assert_eq!(a, "[[2.0, -3.0], [4.0, 5.0]]\n");
    for h in [
        "{'descr': '<f8', 'shape': (2,), 'fortran_order': False}",
        "{'descr': '<f8', 'shape': (0,), 'fortran_order': print('x')}",
        "{'descr': '|O', 'shape': (0,), 'fortran_order': False}",
    ] {
        let mut file = b"\x93NUMPY\x01\x00".to_vec();
        file.extend((h.len() as u16).to_le_bytes());
        file.extend(h.as_bytes());
        assert!(npy::load(&file).is_err());
    }
}
#[test]
fn package_module_and_isolation_switches() {
    let mut q = request(&["python3", "-m", "pkg", "7"]);
    let mut files = serde_json::Map::new();
    for (name, src) in [
        ("pkg/__init__.py", "from .values import n\nprint('init')"),
        ("pkg/values.py", "n=6"),
        (
            "pkg/__main__.py",
            "import sys\nfrom . import values\nprint(__name__,__package__,values.n+int(sys.argv[1]))",
        ),
        ("preload/topic.py", "v=5"),
        (".native/site-packages/installed.py", "v=4"),
    ] {
        files.insert(
            format!("/app/{name}"),
            json!({"mode":420,"data_b64":B64.encode(src)}),
        );
    }
    q["files"] = Value::Object(files);
    q["env"] = json!({"PYTHONPATH":"preload"});
    let o = wire(q.clone());
    assert_eq!(o["status"], 0, "{}", stream(&o, "stderr_b64"));
    assert_eq!(stream(&o, "stdout_b64"), "init\n__main__ pkg 13\n");
    q["argv"] = json!([
        "python",
        "-c",
        "import topic, installed; print(topic.v,installed.v)"
    ]);
    assert_eq!(stream(&wire(q.clone()), "stdout_b64"), "5 4\n");
    for (flag, module) in [("-S", "installed"), ("-E", "topic")] {
        q["argv"] = json!(["python", flag, "-c", format!("import {module}")]);
        assert!(stream(&wire(q.clone()), "stderr_b64").contains("ModuleNotFoundError"));
    }
}
#[test]
fn missing_exports_do_not_become_opaque_functions() {
    assert_eq!(
        success(
            "import os\ntry:\n    x=os.missing\nexcept AttributeError:\n    print('absent')\ntry:\n    from numpy import nonexistent\nexcept ImportError:\n    print('unsupported')"
        ),
        "absent\nunsupported\n"
    );
}
#[test]
fn dependent_comprehension_iterables_and_predicates() {
    assert_eq!(
        success("x=4\nprint([(x,y) for x in range(x) if x>0 for y in range(x) if y<2 if x+y>2],x)"),
        "[(2, 1), (3, 0), (3, 1)] 4\n"
    );
    assert_ne!(
        run("print([j for i in range(257) for j in range(257)])")["status"],
        0
    );
}
#[test]
fn inspect_keeps_postponed_annotations_and_bound_defaults() {
    let src = r#"from __future__ import annotations
import inspect
initial=3
async def fetch(rows:list[tuple[int,str]], n:int=initial)->None:
    return n
initial=9
print(inspect.signature(fetch))
print(fetch.__name__,inspect.iscoroutinefunction(fetch),inspect.isfunction(fetch))
"#;
    assert_eq!(
        success(src),
        "(rows: 'list[tuple[int, str]]', n: 'int' = 3) -> 'None'\nfetch True True\n"
    );
    // Interactive code and Rust primitives have no source file.
    let v = run("import inspect\ndef f(): pass\nprint(inspect.getsource(f))");
    assert!(stream(&v, "stderr_b64").contains("OSError"));
    let v = run("import inspect\nprint(inspect.getsource(len))");
    assert!(stream(&v, "stderr_b64").contains("TypeError"));
}
#[test]
fn generator_suspends_retains_bindings_and_runs_finally() {
    let src = r#"events=[]
def seq(n):
    try:
        for i in range(n):
            events.append(i)
            yield i*i
    finally:
        events.append('done')
a=seq(6)
assert not events
print(any(a),next(a))
a.close()
print(next(a,'closed'),events)
"#;
    assert_eq!(success(src), "True 4\nclosed [0, 1, 2, 'done']\n");
    assert!(stream(&run("yield 5"), "stderr_b64").contains("SyntaxError"));
    assert!(
        stream(
            &run("def f():\n    yield next(g)\ng=f()\nnext(g)"),
            "stderr_b64"
        )
        .contains("ValueError")
    );
}
#[test]
fn queues_and_generators_keep_sequences_in_order() {
    let src = r#"from collections import deque
def children(n):
    yield 2*n
    yield 2*n+1
def visit():
    todo=deque([1])
    while todo:
        node=todo.popleft()
        yield node
        if node<4:
            for v in children(node):
                todo.append(v)
g=visit()
print(next(g),[i for i in g if i>2],next(g,None))
"#;
    assert_eq!(success(src), "1 [3, 4, 5, 6, 7] None\n");
}

#[test]
fn generators_bind_outer_iterator_early_and_short_circuit_each_level() {
    assert_eq!(
        success(
            r#"seen=[]
def note(i):
    seen.append(i)
    return i
nums=[1,2,3]
g=(note(x+y) for x in nums if x>1 for y in range(offset))
nums=[]
offset=2
print(seen)
print(next(g),any(g),list(g),seen)
print(all(any(j==i for j in range(4)) for i in range(6)))
print(any(1/x for x in [2,0]),all(x and 1/x for x in [0,2]))
"#
        ),
        "[]\n2 True [3, 4] [2, 3, 3, 4]\nFalse\nTrue False\n"
    );
}

#[test]
fn frame_accounting_excludes_popped_frames_but_keeps_captures_and_returned_objects() {
    let mut vm = Vm::new(Fs::default(), &|| false);
    vm.main(
        command(&[
            "python".into(),
            "-c".into(),
            "def step(x): return x*2.0+1\ndef keep(x): return lambda: x\ndef wrap(x): return [x]"
                .into(),
        ])
        .unwrap(),
    )
    .unwrap();
    let start = vm.budget;
    let step = vm.lookup("step").unwrap();
    for i in 0..1000 {
        assert_eq!(
            vm.call(step.clone(), vec![V::I(i)], Kw::new()).unwrap(),
            V::F((i * 2 + 1) as f64)
        );
    }
    assert_eq!(vm.budget, start);
    let closure = vm
        .call(vm.lookup("keep").unwrap(), vec![V::I(15)], Kw::new())
        .unwrap();
    let kept = vm.budget;
    assert!(kept < start);
    let output = vm
        .call(vm.lookup("wrap").unwrap(), vec![closure], Kw::new())
        .unwrap();
    assert!(vm.budget < kept);
    let inner = vm.items(&output).unwrap().remove(0);
    assert_eq!(vm.call(inner, vec![], Kw::new()).unwrap(), V::I(15));
}

#[test]
fn source_module_assignment_and_percent_formatting() {
    let mut req = request(&[
        "python3",
        "-c",
        r#"import sample
f=sample.f
sample.f=lambda x: 3*x
sample.tag='ok'
print('%s %d %.2e %.1f %%' % (sample.tag,f(5),sample.go(5),3.1))
print(True&False,True|False,True^True)
"#,
    ]);
    req["files"] = json!({"/app/sample.py":{"mode":420,"data_b64":B64.encode("def f(x): return x+1\ndef go(x): return f(x)\n")}});
    let r = wire(req);
    assert_eq!(
        stream(&r, "stdout_b64"),
        "ok 6 1.50e+01 3.1 %\nFalse True False\n"
    );
    assert_eq!(r["status"], 0);
    assert_eq!(run("import math\nmath.sin=0")["status"], 1);
    assert_eq!(run("print('%s' % (1,2))")["status"], 1);
}

#[test]
fn base64_data_and_wire_have_separate_validators() {
    assert_eq!(
        success("import base64\nprint(base64.b64decode('Y! W\\nJj\\n').decode())"),
        "abc\n"
    );
    for code in [
        "'Y WJj',validate=True",
        "'YQ==q',validate=True",
        "'YQ='",
        "'表'",
    ] {
        assert_eq!(
            run(&format!("import base64\nbase64.b64decode({code})"))["status"],
            1
        );
    }
    let mut req = request(&["python3", "-"]);
    req["stdin_b64"] = "Y WJj".into();
    assert_ne!(wire(req)["status"], 0);
}

#[test]
fn self_signal_uses_the_owners_identity_and_cannot_target_another_command() {
    let code = r#"import os, signal, asyncio
pid = os.getpid()
print(pid,os.kill(pid,0))
try:
    os.kill(pid+1, signal.SIGINT)
except PermissionError:
    print('denied')
async def send():
    await asyncio.sleep(0)
    os.kill(pid,signal.SIGINT)
async def main():
    loop = asyncio.get_running_loop()
    loop.create_task(send())
    try:
        await asyncio.Event().wait()
    finally:
        await asyncio.sleep(0)
        print('cleanup')
try:
    asyncio.run(main())
except KeyboardInterrupt:
    print('interrupt')
"#;
    let mut req = request(&["python3", "-c", code]);
    req["env"] = json!({"PID":"65535"});
    assert!(stream(&wire(req.clone()), "stderr_b64").contains("process identity unavailable"));
    let reply = invoke_in_process(
        &serde_json::to_vec(&req).unwrap(),
        &|| false,
        None,
        core::num::NonZeroU32::new(392),
    )
    .unwrap();
    let value: Value = serde_json::from_slice(&reply).unwrap();
    assert_eq!(value["status"], 0, "{}", stream(&value, "stderr_b64"));
    assert_eq!(
        stream(&value, "stdout_b64"),
        "392 None\ndenied\ncleanup\ninterrupt\n"
    );
}
#[test]
fn interrupted_cleanup_reports_failure_without_disclosing_the_path() {
    struct Clock(core::cell::Cell<u64>);
    impl Timer for Clock {
        fn now_ns(&self) -> u64 {
            self.0.get()
        }
        fn wait_until_ns(&self, n: u64) {
            self.0.set(n)
        }
    }
    let clock = Clock(core::cell::Cell::new(0));
    let req = request(&[
        "python",
        "-c",
        r#"import asyncio
async def work():
    try:
        await asyncio.sleep(1)
    finally:
        open('/missing/hidden','w')
async def main():
    await asyncio.gather(asyncio.create_task(work()))
asyncio.run(main())
"#,
    ]);
    let reply = invoke_timed(
        &serde_json::to_vec(&req).unwrap(),
        &|| clock.now_ns() >= 10_000_000,
        Some(&clock),
    )
    .unwrap();
    let v: Value = serde_json::from_slice(&reply).unwrap();
    assert_eq!(v["status"], 130);
    assert_eq!(
        stream(&v, "stderr_b64"),
        "during cancellation: FileNotFoundError\nKeyboardInterrupt\n"
    );
    assert_eq!(v["writes"], json!({}));
}

#[test]
fn utc_is_a_distinct_clock_and_is_never_inferred_from_a_deadline() {
    struct Clock;
    impl Timer for Clock {
        fn now_ns(&self) -> u64 {
            125_000_000
        }
        fn wait_until_ns(&self, _: u64) {
            panic!("unexpected wait")
        }
        fn unix_seconds(&self) -> Option<i64> {
            Some(951782400)
        }
    }
    let source = r#"import time
from datetime import datetime, timezone
print(time.time(), time.monotonic())
d=datetime.now(timezone.utc)
print(d.isoformat(),d.strftime('%Y-%m-%dT%H:%M:%SZ'),d.timestamp())
print(d==datetime.fromisoformat('2000-02-29T00:00:00Z'))
"#;
    let reply = invoke_timed(
        &serde_json::to_vec(&request(&["python", "-c", source])).unwrap(),
        &|| false,
        Some(&Clock),
    )
    .unwrap();
    let v: Value = serde_json::from_slice(&reply).unwrap();
    assert_eq!(v["status"], 0, "{}", stream(&v, "stderr_b64"));
    assert_eq!(
        stream(&v, "stdout_b64"),
        "951782400.0 0.125\n2000-02-29T00:00:00+00:00 2000-02-29T00:00:00Z 951782400.0\nTrue\n"
    );
    let v = run("from datetime import datetime,timezone\nprint(datetime.now(timezone.utc))");
    assert!(stream(&v, "stderr_b64").contains("wall clock required"));
    assert_eq!(
        run("from datetime import datetime; datetime.fromisoformat('2023-04-01T03:40:01+02:00')")["status"],
        1
    );
}
#[test]
fn dict_equality_recurses_and_ignores_key_order() {
    assert_eq!(
        success(
            r#"import json
a=json.loads('{"a":[1,{"b":true}],"c":3}')
b={'c':3,'a':[1,{'b':True}]}
print(a==b, a is b, {1:'v'}=={1.0:'v'})
b['a'][1]['b']=False
print(a!=b,{}=={}, {'x':12}=={'y':12})"#
        ),
        "True False True\nTrue True False\n"
    );
}

#[test]
fn json_numbers_and_user_keys_survive_unified_features() {
    let code = r#"import json
x = json.loads('[2.5,1e-3,{"$serde_json::private::Number":"3.5"}]')
print(x[0]==2.5, x[1]==0.001, x[2]=={"$serde_json::private::Number":"3.5"})
print(json.loads('{"b":0,"a":0,"b":1.5}'))
print(json.loads('{"a":[true,-0.0,null]}'))
"#;
    assert_eq!(
        success(code),
        "True True True\n{'b': 1.5, 'a': 0}\n{'a': [True, -0.0, None]}\n"
    );
    for invalid in ["1.", "001", "1 []", "[1,]", "1e+"] {
        let r = run(&format!("import json\njson.loads('{invalid}')"));
        assert_eq!(r["status"], 1);
        assert!(stream(&r, "stderr_b64").contains("JSONDecodeError"));
    }
}

#[test]
fn classes_bind_the_original_method_and_enclosing_names() {
    assert_eq!(
        success(
            r#"x=6
def make(x):
    class Counter:
        x=5
        def __init__(self,start=1):
            self.n=start
        def step(self,inc):
            self.n+=inc
            return x*self.n
    return Counter
C=make(7)
c=C(start=9)
g=c.step
C.step=lambda self,d: d
print(g(2),c.step(10),c.n,c.x,type(c) is C,isinstance(c,C),c.__class__.__name__)
"#
        ),
        "77 10 11 5 True True Counter\n"
    );
    let r = run("class Child(Base):\n    pass\n");
    assert_eq!(r["status"], 1);
    assert!(stream(&r, "stderr_b64").contains("NotImplementedError"));
}

#[test]
fn heap_does_not_hold_a_list_borrow_across_rich_comparison() {
    let r = run(r#"import heapq
class Bad:
    def __lt__(self, other):
        h.pop()
        return False
h=[Bad()]
heapq.heappush(h,Bad())
"#);
    assert_eq!(r["status"], 1);
    assert!(stream(&r, "stderr_b64").contains("RuntimeError: heap changed"));
    assert_eq!(
        success(
            r#"from heapq import heappush, heappop
class Key:
    def __init__(self,n):
        self.n=n
    def __lt__(self,other):
        return self.n<other.n
    def __str__(self):
        return str(self.n).rjust(2,"0")
h=[]
for n in [7,2,13,-8]:
    heappush(h,Key(n))
print([str(heappop(h)) for i in range(4)])"#
        ),
        "['-8', '02', '07', '13']\n"
    )
}

#[test]
fn lazy_enumeration_skips_transient_pairs_only_when_they_cannot_escape() {
    let mut vm = Vm::new(Fs::default(), &|| false);
    let suite = syntax::parse(
        "xs=range(3000)\nfor i,n in enumerate(xs,1):\n    pass\nassert i==3000 and n==2999",
    )
    .unwrap();
    vm.block(&suite).unwrap();
    assert!(vm.arena.len() < 8);
    assert_eq!(
        success(
            r#"xs=[1,2]
it=enumerate(xs,start=3)
print(next(it))
xs.append(7)
print(list(it),list(it),iter(it) is it)
print([p for p in enumerate([8,9])])
print([(a,b) for a,b in enumerate('ok')])
"#
        ),
        "(3, 1)\n[(4, 2), (5, 7)] [] True\n[(0, 8), (1, 9)]\n[(0, 'o'), (1, 'k')]\n"
    );
}
#[test]
fn reconstructed_tuple_keys_use_the_same_slot() {
    assert_eq!(
        success(
            r#"a={(4,(3,)):1}
k=(4,(3.0,))
print(k in a,a.get(k),a.setdefault(k,2))
a[k]+=4
print(len(a),a[(4,(3,))])"#
        ),
        "True 1 1\n1 5\n"
    );
}

#[test]
fn interactive_transcript_preserves_state_after_failures_and_stops_at_exit() {
    let mut req = request(&["python3", "-qi", "-c", "x=4"]);
    req["stdin_b64"] = B64
        .encode("x\nraise ValueError('bad')\n_ + 1\nexit(12)\nopen('unexpected','w')\n")
        .into();
    let reply = wire(req);
    assert_eq!(reply["status"], 12);
    assert_eq!(stream(&reply, "stdout_b64"), "4\n5\n");
    assert!(stream(&reply, "stderr_b64").contains("ValueError"));
    assert_eq!(reply["writes"], json!({}));
}

#[test]
fn runner_executes_its_visible_source_and_retains_pending_work() {
    let src = r#"import asyncio, inspect
for fn in [asyncio.Runner.run, asyncio.Runner._on_sigint]:
    print(inspect.getsource(fn),end="")
async def child():
    try:
        await asyncio.Event().wait()
    finally:
        await asyncio.sleep(0)
        print("closed")
async def start():
    return asyncio.create_task(child())
async def other():
    return asyncio.get_running_loop()
with asyncio.Runner() as r:
    t=r.run(start())
    print(r.get_loop() is r.run(other()), t.done())
print(t.cancelled())"#;
    let runner = include_str!("runner.py");
    let run = runner
        .split_once("    def run(")
        .unwrap()
        .1
        .split_once("\n\n")
        .unwrap()
        .0;
    let interrupt = runner
        .split_once("    def _on_sigint(")
        .unwrap()
        .1
        .split_once("\n\n")
        .unwrap()
        .0;
    assert_eq!(
        success(src),
        format!("    def run({run}\n    def _on_sigint({interrupt}\nTrue False\nclosed\nTrue\n")
    );
}
#[test]
fn runner_dispatches_real_signal_callback_and_unwinds_with_on_binding_error() {
    let code = r#"import signal, asyncio
real=asyncio.Runner._on_sigint
def handler(self, signum, frame, main_task):
    print("signal", signum)
    return real(self,signum,frame,main_task)
asyncio.Runner._on_sigint=handler
async def interrupt():
    signal.raise_signal(signal.SIGINT)
    await asyncio.sleep(0)
try:
    asyncio.run(interrupt())
except KeyboardInterrupt:
    print("handled")
runner=asyncio.Runner()
loop=runner.get_loop()
try:
    with runner, open("missing"):
        pass
except FileNotFoundError:
    print(loop.is_closed())"#;
    assert_eq!(success(code), "signal 2\nhandled\nTrue\n");
}

#[test]
fn ordered_keys_and_text_indices_survive_promotion_and_reuse() {
    let result = success(
        r#"
d={}
s=set()
for i in range(100):
    k=('x'+str((i*73)%100),'é')
    d[k]=i
    s.add(k)
for i in range(100):
    k=('x'+str((i*73)%100),'é')
    assert d.setdefault(k, -1)==i
    d[k]+=100
    assert k in s
    s.add(k)
print(len(d),len(s),list(d)[1],d[('x73','é')])
s.update(['extra','extra'])
print(len(s | {'extra','new'}), 'extra' in s, ('x0','é') in s)
d[True]=3
d[1.0]+=1
print(d[1],d.get('not-there'),d.get(('x0','é')))
print('ascii'[1],'að🍎'[-1],'ação'[1])
try:
    print('é'[1])
except IndexError:
    print('index')
try:
    print(d[('x101','é')])
except KeyError:
    print('key')
"#,
    );
    assert_eq!(
        result,
        "100 100 ('x73', 'é') 101\n102 True True\n4 None 100\ns 🍎 ç\nindex\nkey\n"
    );
}

#[test]
fn search_growth_observes_cancellation_before_publication() {
    let req = request(&[
        "python3",
        "-c",
        r#"
d={}
s=set()
print('start')
for i in range(5000):
    key=str(i)
    d[key]=i
    s.add((key,'x'))
open('complete','w').write(str(len(s)))
"#,
    ]);
    let ticks = core::cell::Cell::new(0);
    let response = invoke_with_cancel(&serde_json::to_vec(&req).unwrap(), &|| {
        ticks.set(ticks.get() + 1);
        ticks.get() >= 10000
    })
    .unwrap();
    let value: Value = serde_json::from_slice(&response).unwrap();
    assert_eq!(value["status"], 130);
    assert_eq!(stream(&value, "stdout_b64"), "start\n");
    assert_eq!(stream(&value, "stderr_b64"), "KeyboardInterrupt\n");
    assert!(value["writes"].as_object().unwrap().is_empty());
}

#[test]
fn numpy_reduction_preserves_class_and_item_conversion() {
    let code = r#"import numpy as np
i=np.array([[9007199254740993, -5],[3, 2]])
print(i.dtype, i.shape, np.sum(i), type(i.sum()).__name__, isinstance(i.sum(), int))
print(i.sum().dtype, i.sum().shape, type(i.sum().item()).__name__, int(i.sum()))
print(i.sum(axis=0).tolist(),np.sum(i,axis=-1).tolist())
f=np.array([1.,2.,3.])
print(f.mean(), type(np.sum(f)).__name__, f.sum().item(), f.min(), np.max(f))
a,b=np.ogrid[2:6:2,4:0:-1]
mask=(a-2)**2+(b-3)**2<=1
print(type(mask.sum()) is np.int64, mask.sum(), np.sum(mask,axis=-1).tolist())
print(mask.sum().dtype.name, bool(mask.sum()), mask.sum()+2, mask.sum()==3)
print(np.array([9223372036854775807,1]).sum())
"#;
    assert_eq!(
        success(code),
        "int64 (2, 2) 9007199254740993 int64 False\nint64 () int 9007199254740993\n[9007199254740996, -3] [9007199254740988, 5]\n2.0 float64 6.0 1.0 3.0\nTrue 3 [3, 0]\nint64 True 5 True\n-9223372036854775808\n"
    );
}

#[test]
fn numpy_ogrid_is_a_sparse_index_object() {
    let code = r#"from numpy import ogrid
g=ogrid
print(type(g).__name__,g.sparse, type(g[:1,:2]).__name__)
a,b=g[6:-2:-2,-3:5:3]
print(a.shape,b.shape,a.tolist(),b.tolist())
print(g[1:6:2].tolist(),g[3:0].shape)
print(g[:0,:3][0].shape)
"#;
    assert_eq!(
        success(code),
        "OGridClass True tuple\n(4, 1) (1, 3) [[6], [4], [2], [0]] [[-3, 0, 3]]\n[1, 3, 5] (0,)\n(0, 1)\n"
    );
}

#[test]
fn numpy_list_reshape_views_and_distinct_rows() {
    let code = r#"import numpy as np
x=np.array([[600,-1],[2,6],[600,-1],[2,7],[2,6],[600,-1]])
y=x.reshape(3,-1)
z=np.reshape(y,(-1,2))
u,c=np.unique(z,axis=0,return_counts=True)
print(u.shape,u.dtype,u.tolist(),c.tolist(),np.argsort(-c).tolist())
print([int(u[j][1]) for j in np.argsort(-c)])
y[0,2]=88
print(int(x[1][0]),int(z[1,0]),x.shape)
z[0][1]=0
print(int(y[0,1]),int(u[2,1]),np.reshape([4,5],(2,1)).tolist())
t=np.array([2.,-3.,4.,5.])
v=t.reshape((-1,2))
t[2]=7.
print(v.tolist(),t.shape,v.sum())
"#;
    assert_eq!(
        success(code),
        "(3, 2) int64 [[2, 6], [2, 7], [600, -1]] [2, 1, 3] [2, 0, 1]\n[-1, 6, 7]\n88 88 (6, 2)\n0 -1 [[4], [5]]\n[[2.0, -3.0], [7.0, 5.0]] (4,) 11.0\n"
    );
    for expr in [
        "np.array([1,2,3]).reshape(2,-1)",
        "np.array([1,2,3]).reshape(-1,-1)",
        "np.array([[1],[1,2]])",
        "np.array([1,2]).reshape(1,0)",
        "np.ogrid[1:5:0,:3]",
        "np.ogrid[:999999999999,:3]",
        "np.array([1,2]).sum(axis=2)",
    ] {
        let output = run(&format!("import numpy as np\n{expr}\nprint(1)"));
        assert_eq!(output["status"], 1, "{expr}");
        assert_eq!(stream(&output, "stdout_b64"), "");
    }
}
#[test]
fn set_layout() {
    assert_eq!(
        success(
            r#"a=[8,0,16,32,24,40]
print(list(set(a)),list({8,0,16,32,24,40}))
z=8
print(list({z,0,16,32,24,40}),list({n for n in a}))
print(list({-1,-2,6,14,-10}),list(set([-1,-2,6,14,-10])))
print(list({(10,11),(8,0),(0,8),(21,3),(2,1),(8,2)}))
print(list({(x,-x,(x%3,)) for x in [5,8,1,0,10,-1,-2,2]}))
print(list(set([True,1,1.0,False,0,2,2.0])))
print(list(set([0,2305843009213693951,-1,-2,4611686018427387902])))
d={}
for x in a+[8,32]:
 d[x]=-x
print(list(d),list(d.values()),list(set(d)))
"#
        ),
        r#"[0, 32, 8, 40, 16, 24] [0, 32, 16, 8, 24, 40]
[0, 32, 8, 40, 16, 24] [0, 32, 8, 40, 16, 24]
[6, -10, -2, -1, 14] [6, 14, -10, -2, -1]
[(10, 11), (2, 1), (21, 3), (0, 8), (8, 0), (8, 2)]
[(2, -2, (2,)), (0, 0, (0,)), (-2, 2, (1,)), (1, -1, (1,)), (-1, 1, (2,)), (8, -8, (2,)), (10, -10, (1,)), (5, -5, (2,))]
[False, True, 2]
[0, 2305843009213693951, 4611686018427387902, -2, -1]
[8, 0, 16, 32, 24, 40] [-8, 0, -16, -32, -24, -40] [0, 16, 32, 8, 24, 40]
"#
    );
}
#[test]
fn set_grow() {
    assert_eq!(
        success(
            r#"for n in [0,1,4,5,8,9,18,19,75,76,77,150,307,308,309,1231]:
 s=set()
 for i in range(n):
  v=((i*257)%4093,i%7)
  s.add(v)
  s.add(v)
 z=0
 for x,y in s:
  z=(z*65537+x*11+y)%1000000007
 print(n,len(s),z)
"#
        ),
        r#"0 0 0
1 1 0
4 4 133396680
5 5 589928113
8 8 440529187
9 9 146484747
18 18 564265299
19 19 342223533
75 75 89367413
76 76 67953633
77 77 506968186
150 150 41680731
307 307 843028105
308 308 813466280
309 309 65793097
1231 1231 747915237
"#
    );
}
#[test]
fn set_delete() {
    assert_eq!(
        success(
            r#"s=set([1,9,17,25])
s.remove(9)
s.discard(17)
s.discard(17)
s.add(33)
s.add(9)
print(list(s),9 in s,17 in s)
try:
 s.remove(17)
except KeyError:
 print('missing')
print(s.pop(),s.pop(),list(s))
s.clear()
try:
 s.pop()
except KeyError:
 print('empty')
for k in range(7):
 for x in range(24):
  s.add(32*x+k)
 for x in range(23):
  s.remove(32*x+k)
print(list(s),list(s.copy()),list(set(s)))
try:
 s.add((1,[]))
except TypeError:
 print('unhashable')
try:
 for x in s:
  s.remove(x)
except RuntimeError:
 print('mutated')
"#
        ),
        r#"[1, 25, 9, 33] True False
missing
1 25 [9, 33]
empty
[741, 736, 737, 738, 739, 740, 742] [736, 737, 738, 739, 740, 741, 742] [736, 737, 738, 739, 740, 741, 742]
unhashable
mutated
"#
    );
}
#[test]
fn set_merge() {
    assert_eq!(
        success(
            r#"a=set([8,0,16,32,24,40])
b={3,11,19,27,35,43,51}
print(list(a),list(a.copy()),list(set(a)))
print(list(a.union(b)),list(a|b))
a.update(b)
a.update(a)
print(list(a),a==b,b==b.copy())
a.update({96:0,112:1,128:2,144:3})
print(list(a))
"#
        ),
        r#"[0, 32, 8, 40, 16, 24] [0, 32, 16, 8, 24, 40] [0, 32, 16, 8, 24, 40]
[0, 32, 35, 3, 8, 40, 43, 11, 16, 19, 51, 24, 27] [0, 32, 35, 3, 8, 40, 43, 11, 16, 19, 51, 24, 27]
[0, 32, 35, 3, 8, 40, 43, 11, 16, 19, 51, 24, 27] False True
[0, 32, 96, 35, 3, 128, 8, 40, 43, 11, 16, 112, 144, 19, 51, 24, 27]
"#
    );
}
#[test]
fn set_fold() {
    assert_eq!(
        success(
            r#"for x in [8,2]:
 print(list({x,0,16,32,24,40}))
print(list({96,64,0,160,128,32,224,192,48,-16,240,208,16,80,112,144,176,272,256,304,288,320}))
print(list({(0,2),(0,2),(2,0),(2,2),(4,1),(1,4),(2,2)}))
print(list({(4,-1,()), (2,3,()), (0,0,()),(0,-3,())}))
"#
        ),
        r#"[0, 32, 8, 40, 16, 24]
[0, 32, 2, 40, 16, 24]
[0, 256, 128, 64, 192, 320, 144, 16, 272, 208, 80, 160, 32, 288, 96, 224, 48, 176, 304, -16, 240, 112]
[(0, 2), (4, 1), (2, 2), (2, 0), (1, 4)]
[(0, -3, ()), (0, 0, ()), (2, 3, ()), (4, -1, ())]
"#
    );
}
#[test]
fn set_types() {
    assert_eq!(
        success(
            r#"print(list(set([None,0,True,2.5,0.5,2,1.0,-3.75,-2.0,3,-1,0.0])))
print(list(set([(True,0), (1.0,False), (1,0), (-2,-1),(-1,-2)])))
print(list({1,2,3,5,2,1,4,6,0,-1}))
print(list({33,1}),list({33,1,33}))
"#
        ),
        r#"[None, 0, 2.5, True, 0.5, 2, 3, -1, -3.75, -2.0]
[(True, 0), (-1, -2), (-2, -1)]
[0, 1, 2, 3, 4, 5, 6, -1]
[33, 1] [33, 1]
"#
    );
}

#[test]
fn set_iterator_is_live_and_retains_the_source() {
    assert_eq!(
        success(
            r#"s={8,0,16,32,24,40}
it=iter(s)
s.add(8)
print(next(it))
s.remove(32)
try:
 next(it)
except RuntimeError:
 print('size')
print(list(iter({3,1,9})))
it=iter(s)
print(list(it)==list(s))
s.add(32)
print(next(it,None))
"#
        ),
        "0\nsize\n[1, 3, 9]\nTrue\nNone\n"
    );
}
