use super::*;
use core::{cell::Cell, num::NonZeroU32};

fn request(argv: &[&str]) -> NativeRequest {
    NativeRequest {
        v: 1,
        cwd: "/work".into(),
        argv: argv.iter().map(|s| (*s).into()).collect(),
        ..Default::default()
    }
}
fn run(code: &str) -> NativeResponse {
    invoke_native(request(&["python3", "-c", code]), Context::default()).unwrap()
}
fn ok(r: NativeResponse) -> NativeResponse {
    assert_eq!(r.status, 0, "{}", String::from_utf8_lossy(&r.stderr));
    r
}

#[test]
fn raw_entry_ownership_and_offline_policy() {
    for name in ["python", "/bin/python3", "pip", "pip3"] {
        assert!(owns(name));
    }
    for name in ["python3.13", "/usr/bin/pipx", "other"] {
        assert!(!owns(name));
        assert!(invoke_native(request(&[name]), Context::default()).is_none());
    }
    let mut bad = request(&["python"]);
    bad.v = 2;
    assert_eq!(invoke_native(bad, Context::default()).unwrap().status, 1);
    assert_eq!(
        invoke_native(request(&[]), Context::default())
            .unwrap()
            .status,
        1
    );
    let mut opts = request(&[
        "python3",
        "-uES",
        "-m",
        "pip",
        "install",
        "-f",
        "wheels",
        "distro==1.1",
    ]);
    opts.env.insert("PIP_TARGET".into(), "dest".into());
    let plan = wheel_plan(pip_args(&opts.argv).unwrap(), &opts.env).unwrap();
    assert_eq!((plan.dest.as_ref(), plan.links), ("dest", "wheels"));
    assert!(plan.matches("distro-1.1-py3-none-any.whl"));
    assert!(!plan.matches("distro-1.2-py3-none-any.whl"));
    assert!(!plan.matches("distro-1.1-cp310-abi3-linux.whl"));
    assert_eq!(
        pip_args(&request(&["pip3", "install", "thing"]).argv).unwrap(),
        ["install", "thing"]
    );
    assert!(pip_args(&request(&["python", "--", "-m", "pip"]).argv).is_none());
    assert_eq!(invoke_native(opts, Context::default()).unwrap().status, 1);
}
#[test]
fn same_process_identity_file_delta_and_exit_across_entries() {
    let source = "import os,sys\nprint(os.getpid(),input())\nopen('out','wb').write(b'\\x00\\xff')\nsys.exit(261)";
    let mut r = request(&["/bin/python3", "script.py"]);
    r.stdin = b"testing\n".to_vec();
    r.files.insert(
        "/work/script.py".into(),
        NativeFile {
            data: source.as_bytes().to_vec(),
            mode: 0o400,
        },
    );
    let ctx = Context {
        pid: NonZeroU32::new(421),
        ..Default::default()
    };
    let direct = invoke_native(r, ctx.clone()).unwrap();
    assert_eq!(
        direct.status,
        5,
        "{}",
        String::from_utf8_lossy(&direct.stderr)
    );
    assert_eq!(direct.stdout, b"421 testing\n");
    assert_eq!(direct.writes["/work/out"].data, [0, 255]);
    let mut session = Interpreter::new_native(request(&["python"]), ctx).unwrap();
    let cell = session.execute_native(
        &source.replace("open('out','wb').write", "n=open('out','wb').write"),
        b"testing\n",
    );
    assert_eq!(cell, direct);
    assert!(session.is_closed());
    assert_eq!(session.execute_native("print(1)", b"").status, 1);
    let mut r = request(&["python3", "-c", "pass"]);
    r.stdin = vec![0; MAX];
    r.files.insert(
        "/work/z".into(),
        NativeFile {
            data: vec![1],
            mode: 0o600,
        },
    );
    assert!(
        invoke_native(r, Context::default())
            .unwrap()
            .stderr
            .starts_with(b"MemoryError")
    );
}
fn sample(n: usize) -> NativeFile {
    let mut reply = ok(run(&format!(
        "import sqlite3
d=sqlite3.connect('sample')
d.execute('create table t(id integer primary key,v text)')
c=d.cursor()
for i in range({n}):
    c.execute('insert into t values(?,?)',(i,str(i)*45))
d.commit()"
    )));
    reply.writes.remove("/work/sample").unwrap()
}
struct Source {
    data: Vec<u8>,
    reads: Cell<usize>,
    bytes: Cell<usize>,
    fail: Cell<bool>,
}
impl Pages for Source {
    fn size(&self) -> u64 {
        self.data.len() as u64
    }
    fn read_exact_at(&self, off: u64, dst: &mut [u8]) -> Result<(), String> {
        if self.fail.get() {
            return Err("unavailable".into());
        }
        self.reads.set(self.reads.get() + 1);
        self.bytes.set(self.bytes.get() + dst.len());
        dst.copy_from_slice(&self.data[off as usize..off as usize + dst.len()]);
        Ok(())
    }
}
fn pages() -> Rc<Source> {
    Rc::new(Source {
        data: sample(600).data,
        reads: Cell::new(0),
        bytes: Cell::new(0),
        fail: Cell::new(false),
    })
}
fn snapshot(src: &Rc<Source>, mode: u16) -> Snapshot {
    Snapshot {
        path: "/work/db".into(),
        mode,
        pages: src.clone(),
    }
}
#[test]
fn workspace_modes_check_snapshot_before_any_page_operation() {
    struct Unavailable;
    impl Pages for Unavailable {
        fn size(&self) -> u64 {
            panic!("invalid snapshot reached size")
        }
        fn read_exact_at(&self, _: u64, _: &mut [u8]) -> Result<(), String> {
            panic!("invalid snapshot reached read")
        }
    }
    for mode in [0o1644, 0o2644, 0o4644] {
        let ctx = Context {
            snapshot: Some(Snapshot {
                path: "/work/db".into(),
                mode,
                pages: Rc::new(Unavailable),
            }),
            ..Default::default()
        };
        let req = request(&["python3", "-c", "import sqlite3; sqlite3.connect('db')"]);
        let reply = invoke_native(req, ctx.clone()).unwrap();
        assert_eq!(reply.status, 1);
        assert_eq!(reply.stderr, b"invalid snapshot\n");
        assert!(reply.stdout.is_empty() && reply.writes.is_empty());
        assert!(
            matches!(Interpreter::new_native(request(&["python"]),ctx),Err(e) if e=="invalid snapshot")
        );
    }
}
#[test]
fn workspace_modes_install_inherits_without_changing_regular_files() {
    let mut req = request(&["python"]);
    req.dirs.insert("/work".into(), 0o2775);
    let mut fs = Fs::default();
    fs.init(req).unwrap();
    fs.install(
        "/work/site",
        BTreeMap::from([("demo/value.py".into(), b"x=1".to_vec())]),
        None,
    )
    .unwrap();
    let reply = fs.finish(Ok(0), false);
    assert_eq!(reply.mkdirs["/work/site"], 0o2755);
    assert_eq!(reply.mkdirs["/work/site/demo"], 0o2755);
    assert_eq!(reply.writes["/work/site/demo/value.py"].mode, 0o644);
}
#[test]
fn fixed_pages_are_sparse_and_never_writable_even_with_write_bit() {
    let src = pages();
    let ctx = Context {
        snapshot: Some(snapshot(&src, 0o600)),
        ..Default::default()
    };
    let mut s = Interpreter::new_native(request(&["python"]), ctx.clone()).unwrap();
    assert_eq!(src.bytes.get(), 0);
    let r=ok(s.execute_native("import sqlite3\nd=sqlite3.connect('db')\nprint(d.execute('select id from t where id=500').fetchone())",b""));
    assert_eq!(r.stdout, b"(500,)\n");
    assert!(src.bytes.get() > 0 && src.bytes.get() < src.data.len());
    let r=ok(s.execute_native("b=sqlite3.connect('db')\nprint(b.execute('select count(*) from t').fetchone())\nb.commit()",b""));
    assert_eq!(r.stdout, b"(600,)\n");
    assert!(r.writes.is_empty());
    for rejected in [
        "d.execute('delete from t')",
        "open('db','w')",
        "import os; os.remove('db')",
        "import os; os.mkdir('db')",
        "import os; os.chmod('db',511)",
    ] {
        let r = s.execute_native(rejected, b"");
        assert_ne!(r.status, 0, "{rejected}");
        assert!(r.writes.is_empty() && r.removes.is_empty() && r.mkdirs.is_empty());
    }
    let mut collision = request(&["python", "-c", "pass"]);
    collision
        .files
        .insert("/work/db".into(), NativeFile::default());
    assert_eq!(invoke_native(collision, ctx.clone()).unwrap().status, 1);
    let q = request(&["python", "-c", "import sqlite3; sqlite3.connect('db')"]);
    let no_read = Context {
        snapshot: Some(snapshot(&src, 0o200)),
        ..Default::default()
    };
    assert!(
        invoke_native(q.clone(), no_read)
            .unwrap()
            .stderr
            .starts_with(b"PermissionError")
    );
    assert_eq!(s.execute_native("import sys; sys.exit(0)", b"").status, 0);
    assert_eq!(Rc::strong_count(&src), 2); // test fixture and context only
    src.fail.set(true);
    assert!(
        invoke_native(q, ctx)
            .unwrap()
            .stderr
            .starts_with(b"OperationalError")
    );
}
#[test]
fn engine_cancel_aborts_before_python_fetch_and_preserves_earlier_deltas() {
    let src = pages();
    let cancel = || src.bytes.get() > 16 * 1024;
    let q = request(&[
        "python3",
        "-c",
        "import sqlite3\nopen('before','w').write('ok')\nd=sqlite3.connect('db')\nc=d.execute('select count(*) from t a,t b where a.id < b.id')\nprint('after')",
    ]);
    let r = invoke_native(
        q,
        Context {
            snapshot: Some(snapshot(&src, 0o400)),
            cancelled: &cancel,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(r.status, 130, "{}", String::from_utf8_lossy(&r.stderr));
    assert!(r.stdout.is_empty());
    assert_eq!(r.stderr, b"KeyboardInterrupt\n");
    assert_eq!(r.writes.len(), 1);
    assert_eq!(r.writes["/work/before"].data, b"ok");
    assert!(
        src.bytes.get() < src.data.len(),
        "query read {} of {}",
        src.bytes.get(),
        src.data.len()
    );
}
#[test]
fn independent_cursors_discard_unfetched_rows_and_reject_expired_handles() {
    let r = ok(run("import sqlite3
d=sqlite3.connect(':memory:')
a=d.execute('select 1 union all select 2 union all select 3')
b=d.execute('select 7 union all select 8')
print(a.fetchmany(2),b.fetchone(),a.fetchone(),a.fetchone(),b.fetchall())
a.execute('select 4')
try:
    a.execute('select * from missing')
except Exception:
    print(a.fetchone())
a.close()
d.close()
try:
    b.fetchone()
except Exception:
    print('closed')"));
    assert_eq!(
        r.stdout,
        b"[(1,), (2,)] (7,) (3,) None [(8,)]\nNone\nclosed\n"
    );
}
#[test]
fn database_cells_commit_rollback_and_exception_are_isolated() {
    let mut req = request(&["python3"]);
    req.files.insert("/work/db".into(), sample(3));
    let mut s = Interpreter::new_native(req.clone(), Context::default()).unwrap();
    let start = "import sqlite3\nd=sqlite3.connect('db')";
    let count = "print(d.execute('select count(*) from t').fetchone()[0])";
    let r = ok(s.execute_native(
        &format!("{start}\nc=d.execute('delete from t where id=1')"),
        b"",
    ));
    assert!(r.writes.is_empty());
    assert_eq!(ok(s.execute_native(count, b"")).stdout, b"2\n");
    assert_eq!(
        ok(s.execute_native(&format!("d.rollback()\n{count}"), b"")).stdout,
        b"3\n"
    );
    let failed=s.execute_native("c=d.execute('delete from t where id=1')\nd.commit()\nc=d.execute('delete from t')\nraise ValueError('failed')",b"");
    assert_eq!(failed.status, 1);
    assert!(failed.stderr.starts_with(b"ValueError"));
    assert_eq!(failed.writes.len(), 1);
    let check = format!("{start}\n{count}");
    req.argv.extend(["-c".into(), check]);
    assert_eq!(
        ok(invoke_native(req.clone(), Context::default()).unwrap()).stdout,
        b"3\n"
    );
    req.files = failed.writes;
    assert_eq!(
        ok(invoke_native(req, Context::default()).unwrap()).stdout,
        b"2\n"
    );
    assert!(ok(s.execute_native("d.close()", b"")).writes.is_empty());
    assert_eq!(
        ok(s.execute_native(
            "d=sqlite3.connect('db')\nprint(d.execute('select count(*) from t').fetchone()[0])",
            b""
        ))
        .stdout,
        b"2\n"
    );
}
#[test]
fn rejected_publication_discards_private_commit_and_unread_cursor() {
    let db = sample(2);
    let mut req = request(&["python"]);
    req.files.insert(
        "/work/pad".into(),
        NativeFile {
            data: vec![0; MAX - db.data.len()],
            mode: 0o400,
        },
    );
    req.files.insert("/work/db".into(), db);
    let mut s = Interpreter::new_native(req, Context::default()).unwrap();
    // Start with the maximum valid input and fill the remaining workspace
    // through the interpreter. The commit needs more than the old DB image.
    let fill = "for n in range(7):
 with open('extra'+str(n),'wb') as f:
  f.write(b'x'*2097152)";
    assert_eq!(ok(s.execute_native(fill, b"")).writes.len(), 7);
    let r=s.execute_native("import sqlite3\nd=sqlite3.connect('db')\nc=d.execute('insert into t values(?,?)',(22,'x'*25000))\nr=d.execute('select * from t')\nd.commit()",b"");
    assert!(
        r.stderr.starts_with(b"MemoryError"),
        "{}",
        String::from_utf8_lossy(&r.stderr)
    );
    assert!(r.writes.is_empty());
    assert_eq!(s.execute_native("r.fetchone()", b"").status, 1);
    assert_eq!(
        ok(s.execute_native(
            "d=sqlite3.connect('db')\nprint(d.execute('select count(*) from t').fetchone())",
            b""
        ))
        .stdout,
        b"(2,)\n"
    );
}

#[test]
fn cursor_budget_tracks_only_outstanding_rows_and_tuple_conversions() {
    let mut fs = Fs::default();
    let mut q = request(&["python"]);
    q.files.insert("/work/sample".into(), sample(260));
    fs.init(q).unwrap();
    let mut vm = Vm::new(fs, &|| false);
    let db = vm
        .connect("sqlite3.connect", vec![V::text("sample")], Kw::new())
        .unwrap()
        .id()
        .unwrap();
    let c = vm
        .sql_method(db, "cursor", vec![], Kw::new())
        .unwrap()
        .id()
        .unwrap();
    let query = || vec![V::text("select id,v from t")];
    let base = vm.budget;
    let entries = vm.arena.len();
    for _ in 0..5 {
        vm.sql_method(c, "execute", query(), Kw::new()).unwrap();
        assert_eq!(vm.arena.len(), entries);
    }
    let cost = base - vm.budget;
    assert!(cost >= 260 * 45);
    vm.sql_method(c, "fetchone", vec![], Kw::new()).unwrap();
    assert_eq!(vm.arena.len(), entries + 1);
    vm.sql_method(c, "close", vec![], Kw::new()).unwrap();
    assert!(base - vm.budget < cost / 4);
    vm.budget = cost - 1;
    let error = vm
        .sql_method(db, "execute", query(), Kw::new())
        .err()
        .unwrap();
    assert_eq!(error.kind(), "MemoryError");
    assert_eq!(vm.budget, cost - 1);
    let other = vm
        .sql_method(db, "execute", vec![V::text("select 12")], Kw::new())
        .unwrap();
    assert!(
        vm.sql_method(other.id().unwrap(), "fetchone", vec![], Kw::new())
            .is_ok()
    );
}

#[test]
fn context_transactions_and_conflicting_writes() {
    let r = ok(run("import sqlite3
c=sqlite3.connect('test.db')
c.execute('create table a(k integer primary key)')
with c as d:
    d.execute('insert into a values(4)')
try:
    with c:
        c.execute('insert into a values(5)')
        c.execute('insert into a values(4)')
except Exception:
    print(c.execute('select * from a').fetchall())
c.close()"));
    assert_eq!(r.stdout, b"[(4,)]\n");
    let mut q = request(&[
        "python",
        "-c",
        "import sqlite3
c=sqlite3.connect('test.db')
c.execute('insert into a values(7)')
open('test.db','wb').write(b'external')
c.commit()",
    ]);
    q.files = r.writes;
    let err = invoke_native(q, Context::default()).unwrap();
    assert_eq!(err.status, 1);
    assert_eq!(err.writes["/work/test.db"].data, b"external");
}
#[test]
fn native_session_interrupt_rolls_back_and_closes_once() {
    let cancel = Cell::new(false);
    let cb = || cancel.get();
    let ctx = Context {
        cancelled: &cb,
        ..Default::default()
    };
    let mut i = Interpreter::new_native(request(&["python3"]), ctx).unwrap();
    let r=ok(i.execute_native("import sqlite3\nd=sqlite3.connect('sample')\nc=d.execute('create table x(v text)')\nc=d.execute(\"insert into x values('pending')\")",b""));
    cancel.set(true);
    let stop = i.execute_native("d.commit()", b"");
    assert_eq!(stop.status, 130);
    assert!(stop.writes.is_empty() && i.is_closed());
    assert_eq!(i.execute_native("d.commit()", b"").status, 1);
    let mut q = request(&[
        "python",
        "-c",
        "import sqlite3\nprint(sqlite3.connect('sample').execute('select count(*) from x').fetchone())",
    ]);
    q.files = r.writes;
    assert_eq!(
        ok(invoke_native(q, Context::default()).unwrap()).stdout,
        b"(0,)\n"
    );
}

#[test]
fn cancelled_header_prevents_schema_read_and_any_later_side_effects() {
    let src = pages();
    let cancel = || src.reads.get() > 0;
    let q = request(&[
        "python",
        "-c",
        "import sqlite3; sqlite3.connect('db'); open('late','w')",
    ]);
    let r = invoke_native(
        q,
        Context {
            snapshot: Some(snapshot(&src, 0o400)),
            cancelled: &cancel,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(r.status, 130);
    assert!(r.writes.is_empty());
    assert_eq!(src.reads.get(), 1);
}

#[test]
fn external_interrupt_runs_both_finalizers_before_returning_private_deltas() {
    struct Wake(Cell<bool>);
    impl Timer for Wake {
        fn now_ns(&self) -> u64 {
            0
        }
        fn wait_until_ns(&self, _: u64) {
            self.0.set(true);
        }
    }
    let wake = Wake(Cell::new(false));
    let stop = || wake.0.get();
    let source = r#"import asyncio
async def child(i):
    try:
        await asyncio.sleep(60)
    finally:
        with open(f"released-{i}", "w") as out:
            out.write(str(i))
async def main():
    await asyncio.gather(child(2),child(3))
asyncio.run(main())"#;
    let r = invoke_native(
        request(&["python3", "-c", source]),
        Context {
            cancelled: &stop,
            timer: Some(&wake),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(wake.0.get());
    assert_eq!(r.status, 130);
    assert_eq!(r.stderr, b"KeyboardInterrupt\n");
    assert_eq!(r.writes.len(), 2);
    assert_eq!(r.writes["/work/released-2"].data, b"2");
    assert_eq!(r.writes["/work/released-3"].data, b"3");
}

#[test]
fn convex_vector_kkt_and_independent_minima() {
    let r = ok(run(r#"import cvxpy as cp
import numpy as np
x=cp.Variable(3)
p=np.array([2.,3.,4.])
q=np.array([1.,-2.,1.])
f=cp.sum(cp.power(x,4))+cp.sum(cp.multiply(p,x)**2)+cp.square(cp.sum(cp.multiply(q,x)))+0.5*cp.sum_squares(x)
prob=cp.Problem(cp.Minimize(f),[cp.sum(x)==9,x>=0,x<=5])
assert x.value is None
v=prob.solve()
y=x.value.copy()
grad=4*y**3+2*p**2*y+2*np.dot(q,y)*q+y
assert abs(np.sum(y)-9)<1e-7
assert np.max(grad)-np.min(grad)<1e-7
assert abs(v-(np.sum(y**4)+np.sum((p*y)**2)+np.dot(q,y)**2+0.5*np.sum(y**2)))<1e-7
z=cp.Variable(2)
cp.Problem(cp.Minimize(cp.sum_squares(z)),[z>=1.25]).solve()
print(z.value.tolist())
u=cp.Variable(2)
cp.Problem(cp.Minimize(cp.sum_squares(cp.multiply(np.array([1.,2.]),u))),[cp.sum(u)==5,u<=3]).solve()
assert abs(u.value[0]-3)<1e-9 and abs(u.value[1]-2)<1e-9
assert x.value[0]==y[0]
"#));
    assert_eq!(r.stdout, b"[1.25, 1.25]\n");
}

#[test]
fn convex_rejects_infeasible_mixed_and_nonconvex_programs() {
    for body in [
        "cp.Problem(cp.Minimize(cp.sum_squares(x)), [x>=2,cp.sum(x)==1]).solve()",
        "cp.Problem(cp.Minimize(-1*cp.sum_squares(x)),[]).solve()",
        "cp.Problem(cp.Minimize(cp.sum_squares(x)+cp.sum_squares(y)),[]).solve()",
        "cp.Problem(cp.Minimize(cp.sum_squares(x)),[y>=1]).solve()",
        "cp.Problem(cp.Minimize(cp.sum_squares(x)),[]).solve(solver='unavailable')",
        "cp.Variable(-1)",
    ] {
        let r = run(&format!(
            "import cvxpy as cp\nx=cp.Variable(2)\ny=cp.Variable(2)\n{body}\n"
        ));
        assert_eq!(r.status, 1, "{body}");
        assert!(r.writes.is_empty());
    }
}

#[test]
fn reference_counted_numeric_aliases_and_identity() {
    let response = ok(run(r#"import numpy as np
arr=np.ones(2000)
alias=arr
other=arr.copy()
alias[0]=5
assert arr is alias and alias is not other and arr is not None
assert other[0]==1 and arr[0]==5
v=arr
for i in range(1300):
    v=(v+1)*0.5+1
print(v[0],alias[0])"#));
    assert_eq!(response.stdout, b"3.0 5.0\n");
}
#[test]
fn callable_file_iterators_are_lazy_and_stop_on_sentinel() {
    let response = ok(run(r#"with open('bin','wb') as f:
    f.write(b'1234567')
with open('bin','rb') as f:
    xs=iter(lambda: f.read(3), b'')
    assert iter(xs) is xs
    print(next(xs))
    print(b':'.join(xs))
    print(next(xs,None))
a={(1,2),(3,4)}
b=a|{(3,4),(4,5)}
print(len(a),len(b),(4,5) in b)
"#));
    assert_eq!(response.stdout, b"b'123'\nb'456:7'\nNone\n2 3 True\n")
}
#[test]
fn turtle_query_joins_filters_and_rdf_term_identity() {
    let response = ok(run(r#"import rdflib
g=rdflib.Graph()
open('g.ttl','w').write('@prefix t: <urn:test:> . t:p a t:A ; t:key t:x, t:y ; t:name "First" . t:x t:tag "one" . t:y t:tag "two" . t:x t:tag "one" . t:y t:same t:y . t:z t:same t:x .')
g.parse('g.ttl',format='turtle')
matches=g.query('PREFIX k: <urn:test:> SELECT ?name ?tag WHERE { ?value k:tag ?tag . ?s a k:A ; k:key ?value ; k:name ?name . FILTER(CONTAINS(STR(?tag), "w")) }')
for row in matches:
    print(row)
assert len(g.query('SELECT DISTINCT ?s WHERE { ?s t:key ?v }'))==1
assert len(g.query('SELECT ?x WHERE { ?x t:same ?x . }'))==1
assert len(g.query('SELECT ?s WHERE { ?s t:missing ?x . }'))==0
"#));
    assert_eq!(
        response.stdout,
        b"(rdflib.term.Literal('First'), rdflib.term.Literal('two'))\n"
    );
    for script in [
        "g.query('SELECT ?v WHERE { ?v bad:attr ?value . }')",
        "g.query('SELECT ?v WHERE { ?v t:x ?value . } ORDER BY ?v')",
        "g.parse('g', format='json-ld')",
    ] {
        let r = run(&format!("import rdflib\ng=rdflib.Graph()\n{script}"));
        assert_eq!(r.status, 1);
    }
}

#[test]
fn rebuilding_same_directory_keeps_only_the_net_effects() {
    let mut q = request(&[
        "python3",
        "-c",
        r#"import os, shutil
for i in range(2):
    shutil.rmtree("out")
    os.makedirs("out", mode=0o700)
    os.chmod("out", 0o700)
    os.makedirs("out/nested", mode=0o700)
    with open("out/nested/new","w") as f:
        f.write(str(i))
    os.chmod("out/nested/new", 0o600)
"#,
    ]);
    for dir in ["/work/out", "/work/out/nested", "/work/out/drop"] {
        q.dirs.insert(dir.into(), 0o700);
    }
    for path in ["/work/out/drop/old", "/work/out/nested/new"] {
        q.files.insert(
            path.into(),
            NativeFile {
                mode: 0o600,
                data: b"prior".to_vec(),
            },
        );
    }
    let r = ok(invoke_native(q, Context::default()).unwrap());
    assert!(r.mkdirs.is_empty());
    assert_eq!(r.removes, ["/work/out/drop/old", "/work/out/drop"]);
    assert_eq!(r.writes.len(), 1);
    assert_eq!(r.writes["/work/out/nested/new"].data, b"1");
    assert_eq!(r.writes["/work/out/nested/new"].mode, 0o600);
}

#[test]
fn replacing_entries_cannot_publish_conflicting_deltas() {
    for command in ["os.mkdir('out',0o755)", "open('out','w')"] {
        let mut q = request(&[
            "python",
            "-c",
            &format!("import os\nos.rmdir('out')\n{command}"),
        ]);
        q.dirs.insert("/work/out".into(), 0o700);
        let r = invoke_native(q, Context::default()).unwrap();
        assert_eq!(r.status, 1);
        assert_eq!(r.removes, ["/work/out"]);
        assert!(r.writes.is_empty() && r.mkdirs.is_empty());
    }
}

#[test]
fn read_index_metadata_and_engine_version_but_reject_write_pragmas() {
    let r = ok(run(r#"import sqlite3
db=sqlite3.connect(":memory:")
assert sqlite3.sqlite_version == db.execute("select sqlite_version()").fetchone()[0]
db.execute("create table src(id integer, label text)")
db.execute("create index labels on src(label)")
assert db.execute("PRAGMA index_list('src')").fetchone()[1]=='labels'
assert db.execute("PRAGMA index_list('absent')").fetchall()==[]
assert 'é;é;'.count(';')==2
assert 'é;é;'.count('',1,-1)==3
assert 'abc'.count('',5)==0
assert 'aaaaa'.count('aa')==2
"#));
    assert!(r.writes.is_empty());
    let bad = run(r#"import sqlite3
sqlite3.connect(':memory:').execute('PRAGMA user_version=1')"#);
    assert_eq!(bad.status, 1);
}

#[test]
fn character_codes_use_scalars_and_single_bytes() {
    let r = ok(run(
        "print(chr(65), ord('界'), ord(chr(128008)), ord(b'x'), ord(chr(0)))",
    ));
    assert_eq!(r.stdout, b"A 30028 128008 120 0\n");
    for (expr, kind) in [
        ("chr(-1)", "ValueError"),
        ("chr(1114112)", "ValueError"),
        ("chr(55296)", "NotImplementedError"),
        ("chr(2.0)", "TypeError"),
        ("ord('')", "TypeError"),
        ("ord('xy')", "TypeError"),
        ("ord(b'ab')", "TypeError"),
        ("ord(5)", "TypeError"),
        ("chr(1,2)", "TypeError"),
    ] {
        let r = run(expr);
        assert_eq!(r.status, 1, "{expr}");
        assert!(r.stderr.starts_with(kind.as_bytes()), "{expr}");
    }
}

#[test]
fn native_cache_compiles_without_running_and_runs_without_source() {
    let mut r = request(&["python3", "-m", "py_compile", "m.py"]);
    let src = br#"from math import sqrt
def squares(n):
    return [i*i for i in range(n)]
try:
    print(squares(4), int(sqrt(36)))
finally:
    print('finished')
"#;
    r.files.insert(
        "/work/m.py".into(),
        NativeFile {
            mode: 0o644,
            data: src.to_vec(),
        },
    );
    let mut result = ok(invoke_native(r, Context::default()).unwrap());
    assert!(result.stdout.is_empty());
    assert_eq!(result.mkdirs["/work/__pycache__"], 0o755);
    let path = "/work/__pycache__/m.wagent-1.pyc";
    let cache = result.writes.remove(path).unwrap();
    assert!(!cache.data.windows(src.len()).any(|s| s == src));
    let mut run = request(&["python3", path]);
    run.dirs.insert("/work/__pycache__".into(), 0o755);
    run.files.insert(path.into(), cache);
    let reply = ok(invoke_native(run.clone(), Context::default()).unwrap());
    assert_eq!(reply.stdout, b"[0, 1, 4, 9] 6\nfinished\n");
    run.files.get_mut(path).unwrap().data.pop();
    let broken = invoke_native(run, Context::default()).unwrap();
    assert_eq!(broken.status, 1);
    assert!(broken.stderr.starts_with(b"ImportError"));
}

#[test]
fn native_compile_checks_syntax_permissions_and_cancellation() {
    for (src, mode, err) in [
        ("if :\n pass", 0o755, "SyntaxError"),
        ("return 1", 0o755, "SyntaxError"),
        ("1 = 2", 0o755, "SyntaxError"),
        ("def f(a,a): pass", 0o755, "SyntaxError"),
        ("while True:\n break\ncontinue", 0o755, "SyntaxError"),
        ("pass", 0o555, "PermissionError"),
    ] {
        let mut r = request(&["python", "-m", "py_compile", "bad.py"]);
        r.dirs.insert("/work".into(), mode);
        r.files.insert(
            "/work/bad.py".into(),
            NativeFile {
                data: src.as_bytes().to_vec(),
                mode: 0o644,
            },
        );
        let x = invoke_native(r, Context::default()).unwrap();
        assert_eq!(x.status, 1, "{src}");
        assert!(
            String::from_utf8_lossy(&x.stderr).contains(err),
            "{:?}",
            String::from_utf8_lossy(&x.stderr)
        );
        assert!(x.writes.is_empty() && x.mkdirs.is_empty());
    }
    let r = request(&["python", "-m", "py_compile", "missing.py"]);
    let x = invoke_native(
        r,
        Context {
            cancelled: &|| true,
            ..Context::default()
        },
    )
    .unwrap();
    assert_eq!(x.status, 130);
    assert!(x.writes.is_empty());
}

#[test]
fn repeated_compile_uses_sparse_inputs_and_preserves_private_permissions() {
    let mut r = request(&["python3", "-B", "-m", "py_compile", "-"]);
    r.stdin = b"secret.py\n".to_vec();
    let hints = py_compile_inputs(&r.argv, &r.stdin).unwrap();
    let cache = "__pycache__/secret.wagent-1.pyc";
    assert_eq!(hints, ["__pycache__", cache, "secret.py"]);
    assert!(
        py_compile_inputs(
            &request(&["python", "--", "-m", "py_compile", "x.py"]).argv,
            b""
        )
        .unwrap()
        .is_empty()
    );
    r.files.insert(
        "/work/secret.py".into(),
        NativeFile {
            mode: 0o600,
            data: b"print(1)\n".to_vec(),
        },
    );
    let one = ok(invoke_native(r.clone(), Context::default()).unwrap());
    let path = format!("/work/{cache}");
    assert_eq!(one.writes[&path].mode, 0o600);
    let first = one.writes[&path].data.clone();
    r.dirs.extend(one.mkdirs);
    r.files.extend(one.writes);
    r.files.get_mut("/work/secret.py").unwrap().data = b"print(2)\n".to_vec();
    let next = ok(invoke_native(r, Context::default()).unwrap());
    assert!(next.mkdirs.is_empty());
    assert_ne!(first, next.writes[&path].data);
    assert_eq!(next.writes[&path].mode, 0o600);
}

#[test]
fn sqlite_description_tracks_the_statement_not_pending_rows() {
    let x = ok(run(r#"import sqlite3
db=sqlite3.connect(':memory:')
a=db.cursor()
print(a.description)
a.execute('create table docs(v text)')
print(a.description)
a.execute('select v as label, v as label from docs')
b=db.execute('select 1 as other')
print(a.fetchall(), [d[0] for d in a.description])
first=a.description
print(first is a.description, first[0])
print(b.fetchone())
b.close()
print(b.description)
a.execute('select 2 as num')
print(a.fetchone(), a.description[0][0], first[0][0])
a.execute("insert into docs values ('v')")
print(a.description)
db.close()
print(b.description[0][0])
"#));
    assert_eq!(
        String::from_utf8(x.stdout).unwrap(),
        "None\nNone\n[] ['label', 'label']\nTrue ('label', None, None, None, None, None, None)\n(1,)\n(('other', None, None, None, None, None, None),)\n(2,) num label\nNone\nother\n"
    );
}

#[test]
fn frame_preview_uses_displayed_rows_and_type_specific_padding() {
    let r = ok(run(r#"import pandas as pd
f=pd.DataFrame({'n':[-12,3,8],'label':['x','yo','pebbles']})
print(f.head(2))
print(f)
print(pd.DataFrame({'key':['a','b'],'longflag':[True,False]}))
"#));
    assert_eq!(
        String::from_utf8(r.stdout).unwrap(),
        "    n label\n0 -12     x\n1   3    yo\n    n    label\n0 -12        x\n1   3       yo\n2   8  pebbles\n  key  longflag\n0   a      True\n1   b     False\n"
    );
}
#[test]
fn grouped_series_retains_order_and_calls_real_python_functions() {
    let r = ok(run(r#"import pandas as pd
f=pd.DataFrame({'g':['z','a','z',None],'v':[3,1,2,9]})
print(f.head(3))
print(len(f),len(f.head(-2)),len(f.head(0)))
print(f['g'].nunique(),f['g'].nunique(dropna=False))
groups=f.groupby('g')
print(groups['v'].apply(list).to_dict())
print(groups['v'].apply(lambda x: max(x)).to_dict())
for k, rows in groups:
    print(k, len(rows))
"#));
    assert_eq!(
        String::from_utf8(r.stdout).unwrap(),
        "   g  v\n0  z  3\n1  a  1\n2  z  2\n4 2 0\n2 3\n{'a': [1], 'z': [3, 2]}\n{'a': 1, 'z': 3}\na 1\nz 2\n"
    );
}

#[test]
fn groupby_handles_explicit_dropna_and_first_seen_order() {
    let code = r#"import pandas as pd
f=pd.DataFrame({'g':['z',None,'a','z',None],'v':[3,9,1,2,8]})
print(f.groupby('g',dropna=True)['v'].apply(list).to_dict())
for k, rows in f.groupby('g', dropna=False, sort=False):
    print(list(rows['v']))
for k, rows in f.groupby('g', sort=True, dropna=False):
    print(list(rows['v']))
"#;
    assert_eq!(
        ok(run(code)).stdout,
        b"{'a': [1], 'z': [3, 2]}\n[3, 2]\n[9, 8]\n[1]\n[1]\n[3, 2]\n[9, 8]\n"
    );
    let bad = run(&code.replace("dropna=True", "dropna='False'"));
    assert_eq!(bad.status, 1);
    assert!(bad.stderr.starts_with(b"TypeError"));
}

#[test]
fn csv_dates_convert_whole_columns_and_preserve_invalid_text() {
    let code = r#"import pandas as pd
f=pd.read_csv('log.csv',parse_dates=['d','other'])
print(f['d'][1].strftime('%Y/%m/%d'),f['other'][0],f['d'].nunique())
"#;
    let mut r = request(&["python3", "-c", code]);
    r.files.insert(
        "/work/log.csv".into(),
        NativeFile {
            mode: 0o444,
            data: b"d,other\n2023-05-01,2023-11-01\n2024-02-29,not-a-date\n2023-05-01,\n".to_vec(),
        },
    );
    let out = ok(invoke_native(r.clone(), Context::default()).unwrap());
    assert_eq!(out.stdout, b"2024/02/29 2023-11-01 2\n");
    r.argv[2] = code.replace("['d','other']", "['absent']");
    let err = invoke_native(r, Context::default()).unwrap();
    assert_eq!(err.status, 1);
    assert!(err.stderr.starts_with(b"ValueError"));
}

#[test]
fn schema_checks_nested_arrays_types_omissions_and_schema_errors() {
    let result = ok(run(r#"import jsonschema
from jsonschema import validate, ValidationError
s={'type':'object','required':['p'],'additionalProperties':False,
   'properties':{'p':{'type':'array','minItems':1,'items':{'type':['integer','null'],'minimum':2}}}}
print(validate(instance={'p':[None,2,3.0]},schema=s))
for v in [{},{'p':[]},{'p':[1]},{'p':[True]},{'p':[3],'q':0}]:
    try:
        validate(v,s)
    except ValidationError:
        print('invalid')
try:
    validate({}, {'properties':{'missing':{'type':'int'}}})
except jsonschema.SchemaError:
    print('bad schema')
try:
    validate([False],{'enum':[[0]]})
except jsonschema.ValidationError:
    print('distinct')
"#));
    assert_eq!(
        result.stdout,
        b"None\ninvalid\ninvalid\ninvalid\ninvalid\ninvalid\nbad schema\ndistinct\n"
    );
    let err = run("import jsonschema\njsonschema.validate({}, {'properties':{'a':{'$ref':'#'}}})");
    assert_eq!(err.status, 1);
    assert!(err.stderr.starts_with(b"NotImplementedError"));
}

#[test]
fn frame_connections_bind_data_and_execute_real_window_queries() {
    let r = ok(run(r#"import duckdb, pandas as pd
f=pd.DataFrame({'g':['a','b','a','a'],'v':[7,20,8,7]})
c=duckdb.connect()
c.register('values table',f)
q='WITH s AS (SELECT g,v,ROW_NUMBER() OVER(PARTITION BY g ORDER BY v DESC) AS pos FROM "values table" WHERE v>?) SELECT g,v FROM s WHERE pos=1 ORDER BY g'
print(c.execute(q,[3]).df()['v'].sum(),c.df())
print(c.execute(q,[10]).df()['g'][0])
c.register('values table',pd.DataFrame({'g':["'a"],'v':[90]}))
print(c.execute(q,[0]).df()['g'][0])
c.close()
try:
    c.execute('select 1')
except Exception:
    print('closed')
"#));
    assert_eq!(r.stdout, b"28.0 None\nb\n'a\nclosed\n");
}
#[test]
fn frame_select_is_private_and_dates_are_tokenized() {
    let r = ok(run(r#"import duckdb, pandas as pd
from datetime import date
c=duckdb.connect()
c.register('t',pd.DataFrame({'d':[date(2020,2,28),date(2020,2,29)]}))
print(c.execute("SELECT 'date ''bad''' as label FROM t WHERE d>=date /*a*/ '2020-02-29'").df()['label'][0])
for sql in ["drop table t","select DATE '2021-02-29'","select 1;select 2"]:
    try:
        c.execute(sql)
    except Exception:
        print('error',c.df())
try:
    duckdb.connect().execute("select * from t")
except Exception:
    print('isolated')
"#));
    assert_eq!(
        r.stdout,
        b"date 'bad'\nerror None\nerror None\nerror None\nisolated\n"
    );
}

#[test]
fn frame_connection_bounds_and_cancellation() {
    for query in ["select ?", "select :name", "select ?5"] {
        let r = run(&format!(
            "import duckdb\nduckdb.connect().execute('{query}')"
        ));
        assert_eq!(r.status, 1);
        assert!(r.stderr.starts_with(b"ProgrammingError"));
    }
    let r = run(r#"import duckdb, pandas as pd
f=pd.DataFrame({'x':[1]*34000})
duckdb.connect().register('l',f).register('r',f).execute('select x from l')
"#);
    assert_eq!(r.status, 1);
    assert!(r.stderr.starts_with(b"MemoryError"));
    let polls = Cell::new(0);
    let cancel = || {
        polls.set(polls.get() + 1);
        polls.get() > 600
    };
    let r = invoke_native(
        request(&[
            "python3",
            "-c",
            r#"import duckdb, pandas as pd
f=pd.DataFrame({'x':[1]*2000})
c=duckdb.connect()
c.register('t',f)
print('registered')
c.execute('select sum(x) from t')
print('done')
"#,
        ]),
        Context {
            cancelled: &cancel,
            ..Context::default()
        },
    )
    .unwrap();
    assert_eq!(r.status, 130);
    assert_eq!(r.stdout, b"registered\n");
    assert!(r.writes.is_empty());
}

#[test]
fn ranges_are_immutable_lazy_sequences_with_independent_iterators() {
    let r = ok(run(r#"r=range(11,-3,-3)
print(r,r.start,r.stop,r.step,list(r),list(reversed(r)))
print(r[-2],r[2:4],list(r[::-2]),r.index(2),r.count(8),8.0 in r,False in r)
print(range(4,5,9)==range(4,6,2),r==list(r),bool(range(0)),isinstance(r,range))
a=iter(r)
b=iter(r)
print(next(a),next(a),next(b),list(a),list(a),next(a,999))
for k in range(100):
    for i in range(k,60000):
        assert i==k
        break
print(sum(range(1,10,2)))
"#));
    assert_eq!(r.stdout,b"range(11, -3, -3) 11 -3 -3 [11, 8, 5, 2, -1] [-1, 2, 5, 8, 11]\n2 range(5, -1, -3) [-1, 5, 11] 3 1 True False\nTrue False False True\n11 8 11 [5, 2, -1] [] 999\n25\n");
    for (src, err) in [
        ("range(65537)", "MemoryError"),
        ("range(0,2,0)", "ValueError"),
        ("range(1,2,3,4)", "TypeError"),
        ("range(0)[0]", "IndexError"),
        ("range(0).append(1)", "AttributeError"),
        ("range(2)[::0]", "ValueError"),
    ] {
        let r = run(src);
        assert_eq!(r.status, 1, "{src}");
        assert!(
            r.stderr.starts_with(err.as_bytes()),
            "{src}: {:?}",
            String::from_utf8(r.stderr)
        );
    }
}

#[test]
fn binary_blocks_respect_allocation_and_workspace_limits() {
    let r = ok(run(r#"block=b'ab'
print(len(3*block+block*True),len(block*(-3)),len(b''*9000000))
with open('blocks','wb') as f:
    f.write(block*3+b'cd')
"#));
    assert_eq!(r.stdout, b"8 0 0\n");
    assert_eq!(r.writes["/work/blocks"].data, b"abababcd");
    let bad = run("print(b'abc' * 9223372036854775807)");
    assert!(bad.stderr.starts_with(b"MemoryError"));
    let bad = run("print(b'abc' + 'def')");
    assert!(bad.stderr.starts_with(b"TypeError"));
    let full = run(
        "with open('blocks','wb') as f:\n    for i in range(33):\n        f.write(b'0'*65536)\n",
    );
    assert_eq!(full.status, 1);
    assert!(full.stderr.starts_with(b"MemoryError"));
    assert_eq!(full.writes["/work/blocks"].data.len(), MAX);
    assert!(full.writes["/work/blocks"].data.iter().all(|&v| v == b'0'));
}

#[test]
fn loop_reuses_dead_temporary_lists_but_preserves_escaping_values() {
    let r = ok(run(r#"keep = []
def rotate(n):
    i = 0
    while i < n:
        batch = [i] * 16000
        if i % 100 == 0:
            keep.append(batch)
        i += 1
    return batch[-1]
print(rotate(300))
print([v[10] for v in keep])
"#));
    assert_eq!(r.stdout, b"299\n[0, 100, 200]\n");

    let held = run("held=[]\nfor i in range(100):\n    held.append([i]*60000)\nprint(len(held))\n");
    assert_eq!(held.status, 1);
    assert!(held.stderr.starts_with(b"MemoryError: allocation budget"));
}

#[test]
fn recycling_follows_cycles_methods_iterators_and_rust_call_arguments() {
    let r = ok(run(r#"class Box:
    def count(self):
        return len(self.items)
def select(first, last):
    return first[0]+last
def worker():
    saved = {}
    for i in range(240):
        batch = [i] * 12000
        cycle = []
        cycle.append(cycle)
        if i == 2:
            a = Box()
            a.items = [batch, cycle]
            saved['method'] = a.count
            saved['ring'] = cycle
            saved['iter'] = iter([batch])
            saved['append'] = batch.append
            a = None
    saved['append'](17)
    print(saved['method'](),saved['ring'][0] is saved['ring'])
    result=next(saved['iter'])
    print(len(result),result[-1])
    return result[1]
print(select([10], worker()))
"#));
    assert_eq!(r.stdout, b"2 True\n12001 17\n12\n");
}

#[test]
fn frame_queries_use_the_current_rows_and_do_not_execute_names_as_sql() {
    let out = ok(run(r#"import pandas as pd, duckdb
db = duckdb.connect()
def query(numbers):
    db.register('odd "table',pd.DataFrame({'a"b':numbers,'label':['?','x',None]}))
    sql = 'SELECT rowid AS id, "a""b" AS n, label FROM "odd ""table" WHERE "a""b" > ? ORDER BY id'
    f = db.execute(sql,[2]).df()
    print(f['id'][0], f['n'].sum(), len(f))
query([17,33,45])
query([1,7,1])
db.unregister('odd "table')
try:
    db.execute('SELECT * FROM "odd ""table"')
except Exception:
    print('removed', db.df())
db.register('r',pd.DataFrame({'n':[17,33,45]}))
print(db.execute('SELECT n FROM r').df().head())
"#));
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(
        text.starts_with("1 95.0 3\n2 7.0 1\nremoved None\n"),
        "{text}"
    );
    assert!(text.ends_with("2  45\n"), "{text}");
}

#[test]
fn private_frame_schema_rejects_collisions_and_sql_side_effects() {
    let out = ok(run(r#"import pandas as pd, duckdb
db=duckdb.connect()
for name,cols in [('sqlite_master',{'a':[1]}),('t',{'x':[1],'X':[2]})]:
    try:
        db.register(name,pd.DataFrame(cols))
        db.execute('select 1')
    except Exception:
        print('blocked')
    db.unregister(name)
db.register('t',pd.DataFrame({'n':[4,5,6]}))
for stmt in ['drop table t', 'select 1; delete from t', 'pragma index_list(t)', 'explain select * from t']:
    try:
        db.execute(stmt)
    except Exception:
        print('blocked',db.df())
print(db.execute('select sum(n) as x from t').df()['x'][0])
"#));
    assert_eq!(
        out.stdout,
        b"blocked\nblocked\nblocked None\nblocked None\nblocked None\nblocked None\n15\n"
    );
}
