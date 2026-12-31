use super::*;
use core::cell::{Cell, RefCell};
use wagent_native_protocol::FileOutput;

#[derive(Default)]
struct Sink {
    files: RefCell<BTreeMap<String, Vec<u8>>>,
    fail: Cell<bool>,
    reads: Rc<Cell<usize>>,
}
struct Page(Vec<u8>, Rc<Cell<usize>>);
impl Pages for Page {
    fn size(&self) -> u64 {
        self.0.len() as u64
    }
    fn read_exact_at(&self, off: u64, b: &mut [u8]) -> Result<(), String> {
        self.1.set(self.1.get() + 1);
        b.copy_from_slice(&self.0[off as usize..off as usize + b.len()]);
        Ok(())
    }
}
impl FileOutput for Sink {
    fn stage(&self, p: &str, m: u16, data: Vec<u8>) -> Result<Rc<dyn Pages>, String> {
        assert!(p.starts_with("/work/"));
        assert_eq!(m, 0o644);
        if self.fail.get() {
            return Err("disk full".into());
        }
        assert!(
            self.files
                .borrow_mut()
                .insert(p.into(), data.clone())
                .is_none()
        );
        Ok(Rc::new(Page(data, self.reads.clone())))
    }
    fn discard(&self, p: &str) -> Result<(), String> {
        self.files.borrow_mut().remove(p).ok_or("not staged")?;
        Ok(())
    }
}
#[derive(Default)]
struct Clock {
    sink: Rc<Sink>,
    end: Cell<Option<u64>>,
    turns: Cell<u64>,
    quota: Cell<Option<usize>>,
}
impl Timer for Clock {
    fn now_ns(&self) -> u64 {
        self.turns.get()
    }
    fn wait_until_ns(&self, _: u64) {
        panic!()
    }
    fn workspace_bytes(&self) -> Option<usize> {
        self.quota.get().or(Some(usize::MAX))
    }
    fn execution_deadline_ns(&self) -> Option<u64> {
        self.end.get()
    }
    fn yield_now(&self) {
        self.turns.set(self.turns.get() + 1)
    }
    fn file_output(&self) -> Option<Rc<dyn FileOutput>> {
        Some(self.sink.clone())
    }
}
fn request(code: &str) -> NativeRequest {
    NativeRequest {
        v: 1,
        cwd: "/work".into(),
        argv: vec!["python3".into(), "-c".into(), code.into()],
        ..Default::default()
    }
}
fn run(clock: &Clock, code: &str, stop: &dyn Fn() -> bool) -> NativeResponse {
    invoke_native(
        request(code),
        Context {
            timer: Some(clock),
            cancelled: stop,
            ..Default::default()
        },
    )
    .unwrap()
}
const LOOP: &str = "i=0\nwhile i<2200000:\n i+=1\nprint(i)";
#[test]
fn shared_budget_only_timed_native_commands_yield() {
    let c = Clock::default();
    assert_eq!(run(&c, LOOP, &|| false).stdout, b"2200000\n");
    c.end.set(Some(30_000_000_000));
    let got = run(&c, LOOP, &|| false);
    assert_eq!(got.stdout, b"2200000\n");
    assert!(c.turns.get() > 1);
    let before = c.turns.get();
    let wire =
        serde_json::to_vec(&serde_json::json!({"v":1,"argv":["python","-c",LOOP],"cwd":"/work"}))
            .unwrap();
    let reply: serde_json::Value =
        serde_json::from_slice(&invoke_timed(&wire, &|| false, Some(&c)).unwrap()).unwrap();
    assert_eq!(
        decode(reply["stdout_b64"].as_str().unwrap()).unwrap(),
        b"2200000\n"
    );
    assert_eq!(c.turns.get(), before);
}
#[test]
fn stop_and_deadline_are_checked_on_resumption() {
    let c = Clock::default();
    c.end.set(Some(2));
    let r = run(&c, LOOP, &|| false);
    assert_eq!(r.status, 1);
    assert!(r.stderr.starts_with(b"TimeoutError:"));
    assert_eq!(c.turns.get(), 2);
    c.end.set(Some(u64::MAX));
    let r = run(&c, LOOP, &|| c.turns.get() == 3);
    assert_eq!(r.status, 130);
    assert!(r.stdout.is_empty());
}
const MANY: &str = "for i in range(6):\n with open(str(i),'wb') as f:\n  f.write(b'z'*450000)\n";
#[test]
fn evict_closed_outputs_and_read_or_replace_a_staged_file() {
    let c = Clock::default();
    assert_eq!(run(&c, MANY, &|| false).writes.len(), 6);
    assert!(c.sink.files.borrow().is_empty());
    c.end.set(Some(30_000_000_000));
    let code = format!(
        "{MANY}import os\nprint(len(open('0','rb').read()))\nos.remove('1')\nopen('2','wb').write(b'x')"
    );
    let r = run(&c, &code, &|| false);
    assert_eq!(r.status, 0, "{:?}", String::from_utf8_lossy(&r.stderr));
    assert_eq!(r.stdout, b"450000\n");
    assert!(c.sink.reads.get() > 0);
    assert!(r.removes.is_empty());
    let mut files = c.sink.files.borrow().clone();
    assert!(r.writes.values().map(|f| f.data.len()).sum::<usize>() <= MAX);
    for (p, f) in r.writes {
        assert!(files.insert(p, f.data).is_none());
    }
    assert_eq!(files.len(), 5);
    assert_eq!(files["/work/2"], b"x");
    for i in [0, 3, 4, 5] {
        assert_eq!(files[&format!("/work/{i}")], vec![b'z'; 450000]);
    }
}
#[test]
fn permissions_and_stage_failure_do_not_publish() {
    let c = Clock::default();
    c.end.set(Some(30_000_000_000));
    let mut r = request(MANY);
    r.dirs.insert("/work".into(), 0o555);
    let out = invoke_native(
        r,
        Context {
            timer: Some(&c),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(out.stderr.starts_with(b"PermissionError:"));
    c.sink.fail.set(true);
    let out = run(&c, MANY, &|| false);
    assert_eq!(out.status, 1);
    assert!(out.writes.is_empty());
    assert!(out.stderr.ends_with(b"disk full\n"));
    assert!(c.sink.files.borrow().is_empty());
}

#[test]
fn suspended_loops_keep_identity_and_resume_only_when_consumed() {
    let c = Clock::default();
    c.end.set(Some(30_000_000_000));
    let r = run(
        &c,
        r#"
def values(seq):
    for n in seq:
        yield n
        if n == 7:
            yield 1//0
def take(seq):
    while True:
        result=[]
        for n in values(seq):
            if n<0:
                continue
            result.append(n*n)
            if n == 7:
                break
        return result
print(take([-1,3,7,19]))
"#,
        &|| false,
    );
    assert_eq!(r.stdout, b"[9, 49]\n");
}
#[test]
fn nested_indices_compound_conditions_and_shadowed_binding() {
    let c = Clock::default();
    c.end.set(Some(30_000_000_000));
    let r = run(
        &c,
        r#"
def between(i,n): return 0 <= i < n
def gather(rows):
    n=0
    found={}
    while n<len(rows):
        val=rows[n]
        for i in range(len(val)):
            if between(i,2):
                found[(n,i)]=val[i]
        n+=1
    return found
print(gather(['azd','td'])[(0,1)])
"#,
        &|| false,
    );
    assert_eq!(r.stdout, b"z\n", "{:?}", String::from_utf8_lossy(&r.stderr));
}
#[test]
fn compact_indexes_survive_moving_collection_and_missing_keys() {
    let c = Clock::default();
    c.end.set(Some(30_000_000_000));
    let r = run(
        &c,
        r#"
def pairs(n):
    i=0
    d={}
    while i<n:
        for j in range(1):
            t=(i,i+7+j)
            d[t]=[i,t]
        i+=1
    return d[(n-1,n+6)]
print(pairs(110000))
"#,
        &|| false,
    );
    assert_eq!(
        r.stdout,
        b"[109999, (109999, 110006)]\n",
        "{:?}",
        String::from_utf8_lossy(&r.stderr)
    );
    assert!(c.turns.get() > 10);
    let r = run(&c, "m={}\nwhile True:\n print(m['absent'])", &|| false);
    assert_eq!(r.status, 1);
    assert!(r.stderr.starts_with(b"KeyError"));
}

#[test]
fn authorized_workspace_replaces_deletes_and_bounds_each_version() {
    let c = Clock::default();
    c.end.set(Some(u64::MAX));
    let mut vm = Vm::in_context(
        Fs::default(),
        &Context {
            timer: Some(&c),
            ..Default::default()
        },
    );
    vm.fs.init(request("pass")).unwrap();
    vm.schedule();
    let fs = &mut vm.fs;
    let block = vec![1; MAX];
    for i in 0..8 {
        let p = format!("/work/{i}");
        fs.write(&p, &block[..MAX - usize::from(i == 7)], 0, true)
            .unwrap();
        fs.closed.insert(p);
    }
    assert_eq!(fs.space_for("/work/extra"), 1);
    fs.write("/work/7", b"x", MAX - 1, false).unwrap();
    assert_eq!(fs.space_for("/work/extra"), 0);
    assert!(fs.write("/work/extra", b"x", 0, true).is_err());
    assert!(!fs.is_file("/work/extra"));
    fs.write("/work/0", b"changed", 0, true).unwrap();
    assert_eq!(fs.space_for("/work/extra"), MAX - 7);
    fs.closed.insert("/work/0".into());
    vm.path_call("os.remove", vec![V::text("1")], Kw::new())
        .unwrap();
    let fs = &mut vm.fs;
    fs.write("/work/extra", &block, 0, true).unwrap();
    assert_eq!(fs.space_for("/work/1"), MAX - 7);
    fs.closed.insert("/work/extra".into());
    assert!(fs.write("/work/extra", b"z", MAX, false).is_err());
    assert_eq!(fs.read("/work/0").unwrap(), b"changed");
}
#[test]
fn instructions_stop_at_the_total_not_the_quantum() {
    let c = Clock::default();
    c.end.set(Some(u64::MAX));
    let mut vm = Vm::new(Fs::default(), &|| false);
    vm.timer = Some(&c);
    assert_eq!(vm.left, 1_000_000_000);
    // Start near the end. The real register loop below runs to exhaustion.
    vm.left = 65537;
    vm.schedule();
    for _ in 1..65537 {
        vm.tick().unwrap();
    }
    assert_eq!(vm.left, 1);
    vm.tick().unwrap();
    assert_eq!(vm.left, 0);
    assert!(vm.tick().is_err());
    assert_eq!(vm.left, 0);
    assert_eq!(c.turns.get(), 1);
}

#[test]
fn mutation_and_iterator_bindings_are_shared_with_the_caller() {
    let c = Clock::default();
    c.end.set(Some(u64::MAX));
    let r = run(
        &c,
        r#"
def visit(source, out):
    while True:
        for x in source:
            source = []
            out.append(x)
        return out
x = []
y = visit('αβ', x)
print(x, x is y)
"#,
        &|| false,
    );
    assert_eq!(
        r.stdout,
        "['α', 'β'] True\n".as_bytes(),
        "{:?}",
        String::from_utf8_lossy(&r.stderr)
    );
}
#[test]
fn mutation_before_an_exception_survives_but_effects_never_restart() {
    let c = Clock::default();
    c.end.set(Some(u64::MAX));
    let r = run(
        &c,
        r#"
def act(dest, seq):
    while True:
        for n in seq:
            dest[n]=10//n
        break
x={}
try:
    act(x,[5,0,2])
except ZeroDivisionError:
    print(x[5], len(x))
"#,
        &|| false,
    );
    assert_eq!(
        r.stdout,
        b"2 1\n",
        "{:?}",
        String::from_utf8_lossy(&r.stderr)
    );
}
#[test]
fn explicit_workspace_grant_is_not_a_stream_or_file_grant() {
    let c = Clock::default();
    c.end.set(Some(u64::MAX));
    c.quota.set(Some(400000));
    let r = run(
        &c,
        "open('a','wb').write(b'x'*400000)\nopen('b','wb').write(b'x')",
        &|| false,
    );
    assert_eq!(r.status, 1);
    assert!(r.stderr.starts_with(b"MemoryError"));
    assert!(r.writes.is_empty());
    c.quota.set(Some(2 * WORKSPACE_BYTES));
    let r = run(&c, "open('a','wb').write(b'x'*2097153)", &|| false);
    assert_eq!(r.status, 1);
    let r = run(&c, "print('z'*2097152)", &|| false);
    assert_eq!(r.status, 1);
    let r = run(
        &c,
        "for n in range(17):\n with open(str(n), 'wb') as f:\n  f.write(b'y'*1048576)",
        &|| false,
    );
    assert_eq!(r.status, 1);
    assert!(r.stderr.starts_with(b"MemoryError"));
    assert!(r.writes.is_empty());
}
#[test]
fn register_loop_interrupt_and_total_are_terminal() {
    let c = Clock::default();
    c.end.set(Some(u64::MAX));
    let code = "i=0\nwhile True:\n for x in range(3):\n  i+=x";
    let r = run(&c, code, &|| c.turns.get() >= 2);
    assert_eq!(r.status, 130);
    let r = run(&c, code, &|| false);
    assert_eq!(r.stderr, b"TimeoutError: instruction limit\n");
    assert_eq!(c.turns.get(), 2 + 1_000_000_000 / 65536);
}

#[test]
fn moving_closed_outputs_keeps_only_the_last_version() {
    let c = Clock::default();
    c.end.set(Some(u64::MAX));
    c.quota.set(Some(2_700_000));
    let code = format!(
        "{MANY}import os\nos.rename('0','new')\nos.replace('1','new')\nopen('new','wb').write(b't')\nprint(open('new','rb').read())"
    );
    let r = run(&c, &code, &|| false);
    assert_eq!(
        r.stdout,
        b"b't'\n",
        "{:?}",
        String::from_utf8_lossy(&r.stderr)
    );
    assert_eq!(r.status, 0);
    let pending = c.sink.files.borrow();
    assert_eq!(pending.len() + r.writes.len(), 5);
    assert!(!pending.contains_key("/work/0") && !pending.contains_key("/work/1"));
    assert!(r.removes.is_empty());
    assert_eq!(r.writes["/work/new"].data, b"t");
}
#[test]
fn mixed_changes_and_interruption_cannot_publish_an_inline_suffix() {
    let c = Clock::default();
    c.end.set(Some(30_000_000_000));
    let r = run(&c, &format!("{MANY}import os\nos.mkdir('dir')"), &|| false);
    assert_ne!(r.status, 0);
    assert!(r.writes.is_empty() && r.mkdirs.is_empty());
    // The owner discards the pending set on nonzero status.
    let c = Clock::default();
    c.end.set(Some(30_000_000_000));
    let r = run(
        &c,
        &format!("{MANY}while True:\n for i in range(10):\n  pass"),
        &|| c.turns.get() > 0,
    );
    assert_eq!(r.status, 130);
    assert!(r.writes.is_empty() && !c.sink.files.borrow().is_empty());
}
#[test]
fn closing_over_a_sequence_does_not_turn_a_generator_into_a_list() {
    let c = Clock::default();
    c.end.set(Some(u64::MAX));
    let r = run(
        &c,
        r#"
def f(items):
    while True:
        for x in items:
            steps=(8//n for n in x)
            return next(steps)
print(f([[2,0]]))
"#,
        &|| false,
    );
    assert_eq!(r.stdout, b"4\n", "{:?}", String::from_utf8_lossy(&r.stderr));
}

#[test]
fn overflowing_a_word_keeps_the_python_integer_and_hash_key() {
    let c = Clock::default();
    c.end.set(Some(u64::MAX));
    let r = run(
        &c,
        r#"
def large(xs):
    m={}
    while True:
        for x in xs:
            n=x*x
            m[n]=n//7
        return (m[70000*70000], -n % 11, abs(-n))
print(large([3,70000]))
"#,
        &|| false,
    );
    assert_eq!(
        r.stdout,
        b"(700000000, 6, 4900000000)\n",
        "{:?}",
        String::from_utf8_lossy(&r.stderr)
    );
}

#[test]
fn scope_changes_are_visible_across_compiled_calls_and_empty_iterations() {
    let c = Clock::default();
    c.end.set(Some(30_000_000_000));
    let r = run(
        &c,
        r#"
counter = 0
def current():
    return counter
while counter < 3:
    for _ in range(1):
        counter += 1
        print(current())
"#,
        &|| false,
    );
    assert_eq!(r.stdout, b"1\n2\n3\n");
    let r = run(
        &c,
        r#"
def last(xs):
    while True:
        for x in xs:
            pass
        return x
print(last([]))
"#,
        &|| false,
    );
    assert!(r.stderr.starts_with(b"NameError") || r.stderr.starts_with(b"UnboundLocalError"));
}

fn interactive() -> Interpreter<'static> {
    let mut req = request("");
    req.argv.truncate(1);
    Interpreter::new_native(req, Context::default()).unwrap()
}
#[test]
fn scheduling_never_refills_a_partially_used_vm() {
    let c = Clock::default();
    c.end.set(Some(u64::MAX));
    let mut vm = Vm::new(Fs::default(), &|| false);
    assert_eq!(vm.left, 1_000_000_000);
    vm.tick().unwrap();
    vm.timer = Some(&c);
    vm.schedule();
    assert_eq!(vm.left, 999_999_999);
}
#[test]
fn direct_quota_and_per_file_limits_are_independent() {
    let mut fs = Fs::default();
    fs.init(request("pass")).unwrap();
    let block = vec![7; MAX];
    for n in 0..8 {
        let end = MAX - usize::from(n == 7);
        fs.write(&format!("/work/{n}"), &block[..end], 0, true)
            .unwrap();
    }
    assert_eq!(fs.space_for("/work/tail"), 1);
    fs.write("/work/7", b"!", MAX - 1, false).unwrap();
    assert_eq!(fs.space_for("/work/tail"), 0);
    assert!(fs.write("/work/tail", b"!", 0, true).is_err());
    assert!(!fs.is_file("/work/tail"));
    let code = "for i in range(17):\n with open(str(i),'wb') as f:\n  f.write(b'a'*1048576)";
    let fail = invoke_native(request(code), Context::default()).unwrap();
    assert_eq!(fail.status, 1);
    assert!(fail.writes.is_empty());
    let mut py = interactive();
    let fail = py.execute_native(code, b"");
    assert_eq!(fail.status, 1);
    assert!(fail.writes.is_empty() && py.is_closed());
}
#[test]
fn plain_clock_can_constrain_but_not_grant_staging() {
    let c = Clock::default();
    c.quota.set(Some(12));
    let r = run(
        &c,
        "open('a','wb').write(b'x'*12)\nopen('b','wb').write(b'y')",
        &|| false,
    );
    assert_eq!(r.status, 1);
    assert!(r.writes.is_empty());
    assert!(c.sink.files.borrow().is_empty());
}

#[test]
fn repeated_reductions_use_argument_values_and_observe_alias_writes() {
    let c = Clock::default();
    c.end.set(Some(u64::MAX));
    let r = run(
        &c,
        r#"
class Series:
 def __init__(self, values):
  self.values = values
 def score(self, weights):
  total = 0
  lookup = {}
  for i,w in enumerate(weights):
   lookup[i] = w
  for i,x in enumerate(self.values):
   total += abs(x-lookup[i])
  return total
v = Series([2,5,8,10])
a = v.values
b = [5,3,9,10]
t = 0
while t < 3:
 for i in range(500):
  z = v.score(b)
 print(z)
 a[t] += 2
 b[t] -= 1
 t += 1
"#,
        &|| false,
    );
    assert_eq!(
        r.stdout,
        b"6\n3\n6\n",
        "{}",
        String::from_utf8_lossy(&r.stderr)
    );
    assert_eq!(c.turns.get(), 0);
}

#[test]
fn no_reuse_of_writes_returns_identity_globals_or_failures() {
    let c = Clock::default();
    c.end.set(Some(u64::MAX));
    let code = r#"
def mutation(x, a):
 for v in x:
  a[0] += v
 return x[0]
def build(x):
 y=[]
 for v in x:
  y.append(v)
 return y
def read(x):
 total=0
 for v in x:
  total += v + factor
 return total
def quot(x):
 total=0
 for v in x:
  total += 6 // v
 return total
x=[1,2]
factor=0
while factor < 2:
 for i in range(2):
  fresh=[0]
  mutation(x,fresh)
  y=build(x)
  print(fresh[0],y[0],read(x),quot(x))
  y[0]=99
 factor+=1
 x[1]-=2
"#;
    let r = run(&c, code, &|| false);
    assert_eq!(
        r.stdout,
        b"3 1 3 9\n3 1 3 9\n",
        "{}",
        String::from_utf8_lossy(&r.stderr)
    );
    assert!(r.stderr.starts_with(b"ZeroDivisionError"));
}

#[test]
fn cached_calls_still_observe_cancellation_and_cannot_mask_side_effects() {
    let c = Clock::default();
    c.end.set(Some(u64::MAX));
    let r = run(
        &c,
        r#"
def scalar(xs):
 n=0
 for v in xs:
  n+=v*v
 return n
i=0
while True:
 for x in range(16):
  i+=scalar([2,7,4])
"#,
        &|| c.turns.get() > 0,
    );
    assert_eq!(r.status, 130);
    let r = run(
        &c,
        r#"
def rewrite(a,b):
 for i in range(1):
  a[i] = 7
 return b[0]
def report(xs):
 for n in xs:
  print(n)
 return 0
i=0
while i<1:
 for n in range(2):
  a=[2]
  print(rewrite(a,[2]),a[0])
  print(rewrite(a,a))
  report([7])
 i+=1
"#,
        &|| false,
    );
    assert_eq!(
        r.stdout,
        b"2 7\n7\n7\n2 7\n7\n7\n",
        "{}",
        String::from_utf8_lossy(&r.stderr)
    );
}

#[test]
fn register_loops_preserve_test_order_unpack_and_late_binding() {
    let c = Clock::default();
    c.end.set(Some(u64::MAX));
    let r = run(
        &c,
        r#"
def mark(v):
 print(v)
 return v
def pair(xs):
 a,b = 3,4
 for x,y in xs:
  a,b = b+x,a+y
  if x==0:
   continue
  if y==4:
   break
 else:
  print(a,b)
 return a+b
step=0
while step<1:
 for items in [[],[(0,1),(2,3)],[(1,4),(9,9)]]:
  print(pair(items))
 for x in range(3):
  if not (mark(x) and mark(x-1)) or (mark(3) and not mark(0)):
   print(-1)
 step+=1
"#,
        &|| false,
    );
    assert_eq!(
        r.stdout,
        b"3 4\n7\n6 7\n13\n12\n0\n-1\n1\n0\n-1\n2\n1\n3\n0\n-1\n",
        "{}",
        String::from_utf8_lossy(&r.stderr)
    );
    let r = run(
        &c,
        r#"
i=0
while i<1:
 for x,y in [(1,2),(3,)]:
  print(x,y)
 i+=1
"#,
        &|| false,
    );
    assert_eq!(r.stdout, b"1 2\n");
    assert!(r.stderr.starts_with(b"ValueError"));
}

#[test]
fn assignment_evaluates_all_operands_before_any_store() {
    let c = Clock::default();
    c.end.set(Some(u64::MAX));
    let r = run(
        &c,
        r#"
def inspect():
 print(a,b)
 return 11
a,b=7,9
i=0
while i<1:
 for j in range(1):
  a,b=b,inspect()
  print(a,b)
  a,a=5,8
  print(a)
  a,b=inspect(),1//0
 i+=1
"#,
        &|| false,
    );
    assert_eq!(
        r.stdout,
        b"7 9\n9 11\n8\n8 11\n",
        "{}",
        String::from_utf8_lossy(&r.stderr)
    );
    assert!(r.stderr.starts_with(b"ZeroDivisionError"));
}

#[test]
fn rotated_loops_keep_live_sources_and_format_ids_select_exact_text() {
    let c = Clock::default();
    c.end.set(Some(u64::MAX));
    let code = r#"
def safe(x,y):
 return x != 0 and 4 // x == y
def check(xs):
 i=0
 while i<1:
  for n in xs:
   if n==0:
    xs.append(2)
   if not safe(n,2) or n<0:
    continue
   print(f'{n:03d}', f'{n:05d}')
  i+=1
 return len(xs)
print(check([0,2,-1,66]))
"#;
    let r = run(&c, code, &|| false);
    assert_eq!(
        r.stdout,
        b"002 00002\n002 00002\n5\n",
        "{}",
        String::from_utf8_lossy(&r.stderr)
    );
    let invalid = code.replace("03d", "129d");
    let r = run(&c, &invalid, &|| false);
    assert!(r.stderr.starts_with(b"MemoryError") && r.stdout.is_empty());
}

#[test]
fn literal_sequences_allocate_fresh_mutable_members_and_preserve_order() {
    let c = Clock::default();
    c.end.set(Some(u64::MAX));
    let code = r#"
def source(k):
 if k and True:
  return [(-1,0,"a"),[1,2,3],k]
 return [[0],[],k]
hits=[]
while True:
 for k in range(4):
  row=source(k)
  if k:
   row[1][0]=k
  hits.append(row)
 break
print(hits[1][1][0],hits[2][1][0],hits[3][1][0])
"#;
    let r = run(&c, code, &|| false);
    assert_eq!(
        r.stdout,
        b"1 2 3\n",
        "{}",
        String::from_utf8_lossy(&r.stderr)
    );
    let r = run(
        &c,
        r#"
def mark(n):
 print(n)
 return n
while True:
 for n in range(3):
  items=[mark(n),1//n,mark(2)]
 break
"#,
        &|| false,
    );
    assert_eq!(r.stdout, b"0\n");
    assert!(r.stderr.starts_with(b"ZeroDivisionError"));
}

#[test]
fn direct_initializers_preserve_aliases_and_order() {
    let c = Clock::default();
    c.end.set(Some(u64::MAX));
    let src = r#"
class Token:
 def __init__(self, xs):
  self.saved=xs
  self.offset=xs.index(3)
class Source:
 def index(self, k):
  print(k)
  return k+7
items=[]
step=0
while step<1:
 for x in [[3,4],[2,3],Source()]:
  v=Token(x)
  items.append(v)
  print(v.offset)
 items[0].saved[0]=77
 print(items[1].saved[0])
 step+=1
"#;
    let r = run(&c, src, &|| false);
    assert_eq!(
        r.stdout,
        b"0\n1\n3\n10\n2\n",
        "{}",
        String::from_utf8_lossy(&r.stderr)
    );
    assert_eq!(r.status, 0);
    let r = run(&c, &src.replace("[2,3]", "[2,0]"), &|| false);
    assert_eq!(r.stdout, b"0\n");
    assert!(r.stderr.starts_with(b"ValueError"));
}
#[test]
fn branch_on_none_keeps_false_values_and_single_evaluation() {
    let c = Clock::default();
    c.end.set(Some(u64::MAX));
    let r = run(
        &c,
        r#"
def pick(x):
 print(x)
 if x==1:
  return None
 return 0
i=0
while i<1:
 for k in range(3):
  v=pick(k)
  if v is not None:
   print(v+4)
 i+=1
"#,
        &|| false,
    );
    assert_eq!(r.stdout, b"0\n4\n1\n2\n4\n");
}

#[test]
fn repeated_reads_end_at_alias_mutation_and_joins() {
    let c = Clock::default();
    c.end.set(Some(u64::MAX));
    let src = r#"
def change(xs):
 xs[0][0]=8
 return 0
i=0
while i<1:
 a=[[3,4]]
 b=a
 print(a[0][0]+a[0][1])
 print(a[0][0]+change(b)+a[0][0])
 for k in [3,8]:
  if k not in a[0]:
   print(k)
  if k in a[0]:
   print(k+1)
 i+=1
"#;
    let r = run(&c, src, &|| false);
    assert_eq!(
        r.stdout,
        b"7\n11\n3\n9\n",
        "{}",
        String::from_utf8_lossy(&r.stderr)
    );
    assert_eq!(r.status, 0);
    let r = run(&c, &src.replace("a=[[3,4]]", "a=[]"), &|| false);
    assert!(r.stdout.is_empty());
    assert!(r.stderr.starts_with(b"IndexError"));
}

#[test]
fn terminal_script_does_not_materialize_dead_maps_or_mask_errors() {
    let c = Clock::default();
    c.end.set(Some(u64::MAX));
    let code = "d={}\ni=0\nwhile i<1:\n for k in range(65537):\n  d[k]=k\n i+=1\nprint(len(d))\n";
    let r = run(&c, code, &|| false);
    assert_eq!(r.stdout, b"65537\n");
    assert_eq!(r.status, 0, "{}", String::from_utf8_lossy(&r.stderr));
    let r = run(&c, &format!("{code}print(1//0)"), &|| false);
    assert_eq!(r.stdout, b"65537\n");
    assert!(r.stderr.starts_with(b"ZeroDivisionError"));
}

#[test]
fn interactive_continuation_sees_compiled_mutation() {
    let c = Clock::default();
    c.end.set(Some(u64::MAX));
    let mut q =
        request("xs=[]\ny=xs\ni=0\nwhile i<1:\n for j in range(2):\n  xs.append(j+3)\n i+=1");
    q.argv.insert(1, "-i".into());
    q.stdin = b"print(y[1])\n".to_vec();
    let r = invoke_native(
        q,
        Context {
            timer: Some(&c),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(r.status, 0);
    assert_eq!(r.stdout, b"4\n", "{}", String::from_utf8_lossy(&r.stderr));
}

#[test]
fn private_rows_snapshot_and_detach_on_first_write() {
    let c = Clock::default();
    c.end.set(Some(u64::MAX));
    let code = r#"
def changed(xs,k):
 rows=[list(r) for r in xs]
 first=rows[0][k]
 rows[0][k]='A'
 rows[0][k]='Z'
 return [first,rows[1][k],''.join([x for line in rows for x in line])]
def exposed(xs):
 rows=[list(r) for r in xs]
 alias=rows[0]
 alias[0]='Q'
 return rows[0][0]
i=0
while i<1:
 for x in ['xy','ay','úy']:
  xs=[x,x]
  y=changed(xs,0)
  print(y[0],y[1],y[2],exposed(xs),xs[0])
 i+=1
"#;
    let r = run(&c, code, &|| false);
    assert_eq!(r.status, 0, "{}", String::from_utf8_lossy(&r.stderr));
    assert_eq!(
        r.stdout,
        "x x Zyxy Q xy\na a Zyay Q ay\nú ú Zyúy Q úy\n".as_bytes()
    );
}

#[test]
fn observed_cells_cover_shape_mutation_and_exceptions() {
    let c = Clock::default();
    c.end.set(Some(u64::MAX));
    let code = r#"
def read(xs):
 rows=[list(v) for v in xs]
 rows[0][0]='?'
 return rows[0][0]+rows[1][1]
xs=['xy','ab']
alias=xs
n=0
while n<1:
 for v in ['ab','xb','xc','']:
  alias[1]=v
  print(read(xs))
 n+=1
"#;
    let r = run(&c, code, &|| false);
    assert_eq!(r.stdout, b"?b\n?b\n?c\n");
    assert_eq!(r.stderr, b"IndexError: list index out of range\n");
    let r = run(&c, &code.replace("'xc',''", "'xc',7"), &|| false);
    assert_eq!(r.stdout, b"?b\n?b\n?c\n");
    assert!(r.stderr.starts_with(b"TypeError"));
}

#[test]
fn projected_scans_restore_fresh_results_and_key_global_values() {
    let c = Clock::default();
    c.end.set(Some(u64::MAX));
    let code = r#"
cols=[0,1]
def matches(xs,ch):
 result=[]
 for j in cols:
  if xs[0][j]==ch:
   result.append([j])
 return result
a=['ad']
z=0
while z<1:
 for s in ['ad','at','ta','ta']:
  a[0]=s
  r=matches(a,'a')
  print(len(r))
  if r:
   print(r[0][0])
   r[0][0]=7
  if s=='ta':
   cols[1]=0
 z+=1
"#;
    let r = run(&c, code, &|| false);
    assert_eq!(
        r.stdout,
        b"1\n0\n1\n0\n1\n1\n0\n",
        "{}",
        String::from_utf8_lossy(&r.stderr)
    );
    assert_eq!(r.status, 0);
}

#[test]
fn repeated_scans_do_not_alias_returns_or_suppress_side_effects() {
    let c = Clock::default();
    c.end.set(Some(u64::MAX));
    let code = r#"
def sample(xs,called):
 pair=[]
 result=[pair,pair]
 for i in range(2):
  if xs[0][i]=='x':
   pair.append(i)
 called.append(3)
 return result
i=0
calls=[]
while i<1:
 for text in ['xa','xb','xx']:
  out=sample([text],calls)
  out[0].append(4)
  print(len(out[1]),len(calls))
 i+=1
"#;
    let r = run(&c, code, &|| false);
    assert_eq!(r.stdout, b"2 1\n2 2\n3 3\n");
    let r = run(&c, &code.replace(" called.append(3)", ""), &|| false);
    assert_eq!(r.stdout, b"2 0\n2 0\n3 0\n");
}

#[test]
fn projected_hits_charge_invocations_and_observe_cancellation() {
    let c = Clock::default();
    c.end.set(Some(u64::MAX));
    let code = r#"
def count(xs,ch):
 n=0
 for i in range(8):
  for j in range(8):
   if xs[i][j]==ch:
    n+=1
 return n
xs=['abcdefgh','abcdefgh','aaaaaaaa','abcdefgh','abcdefgh','abcdefgh','abcdefgh','abcdefgh']
n=0
while n<1:
 for j in range(1000):
  r=count(xs,'a')
 print(r)
 n+=1
"#;
    let r = run(&c, code, &|| false);
    assert_eq!(r.stdout, b"15\n", "{}", String::from_utf8_lossy(&r.stderr));
    assert_eq!(c.turns.get(), 0);
    let r = run(&c, &code.replace("n<1", "True"), &|| c.turns.get() > 0);
    assert_eq!(r.status, 130);
}

#[test]
fn row_escapes_and_unmatched_predicates_cannot_reuse_stale_cells() {
    let c = Clock::default();
    c.end.set(Some(u64::MAX));
    let code = r#"
def shared(xs):
 rows=other=[list(t) for t in xs]
 other[0][0]='x'
 return rows[0][0]
def marked(xs,needle):
 n=0
 for j in range(2):
  if xs[0][j]==needle:
   n+=1
  if xs[0][j]=='q':
   n+=2
 return n
i=0
while i<1:
 for v in ['qa','ma','qq','qm']:
  print(shared([v]),marked([v],'a'))
 i+=1
"#;
    let r = run(&c, code, &|| false);
    assert_eq!(
        r.stdout,
        b"x 3\nx 1\nx 4\nx 2\n",
        "{}",
        String::from_utf8_lossy(&r.stderr)
    );
    assert_eq!(r.status, 0);
}

#[test]
fn copied_rows_preserve_non_ascii_and_write_order() {
    let c = Clock::default();
    c.end.set(Some(u64::MAX));
    let r = run(
        &c,
        r#"
def update(xs):
 rows=[list(v) for v in xs]
 rows[-1][-1]='!'
 return [''.join(v) for v in rows]
i=0
while i<1:
 for v in ['abcd','世界','123456789','x']:
  result=update([v,v])
  print(result[0],result[1])
 i+=1
"#,
        &|| false,
    );
    assert_eq!(
        r.stdout,
        "abcd abc!\n世界 世!\n123456789 12345678!\nx !\n".as_bytes()
    );
}
#[test]
fn set_iteration_and_export_are_consistent() {
    let c = Clock::default();
    c.end.set(Some(u64::MAX));
    let r = run(
        &c,
        r#"def collect_keys(s):
 n=0
 seen={8,0,16,32,24,40}
 while n<2:
  for a in s:
   seen.add(a*2+n)
  n+=1
 out=[]
 for x in seen:
  out.append(x)
 return out,seen
s={-1,-2,6,14,-10}
out,t=collect_keys(s)
print(out,list(t),list(s))
"#,
        &|| false,
    );
    assert_eq!(r.stdout,br#"[0, 8, 12, 13, 16, 24, 28, 29, 32, 40, -20, -19, -1, -4, -3, -2] [0, 8, 12, 13, 16, 24, 28, 29, 32, 40, -20, -19, -1, -4, -3, -2] [6, -10, -2, -1, 14]
"#, "{:?}",String::from_utf8_lossy(&r.stderr));
}

#[test]
fn projected_trees_share_the_word_limit_not_an_extra_container_limit() {
    let clock = Clock::default();
    clock.end.set(Some(u64::MAX));
    let src = r#"
def positions(rows,needle):
 return [[(i,j)] for i in range(3) for j in range(5) if rows[i][j]==needle]
n=0
total=0
while n<1:
 for k in range(1000):
  a=positions(['.p..p','..p..','...p.'],'p')
  total+=len(a[0])
  a[0].append(7)
 n+=1
print(total,a[3][0][1])
"#;
    let r = run(&clock, src, &|| false);
    assert_eq!(
        r.stdout,
        b"1000 3\n",
        "{}",
        String::from_utf8_lossy(&r.stderr)
    );
    assert_eq!(r.status, 0);
    // A scalar match repeated on identical inputs should not rescan every
    // row. Each returned nested list must still be independent of the last.
    assert_eq!(clock.turns.get(), 0);
}

#[test]
fn projected_predicates_preserve_defaults_mutation_and_late_errors() {
    let clock = Clock::default();
    clock.end.set(Some(u64::MAX));
    let src = r#"
def mark(rows,stop,col=1):
 data=[list(row) for row in rows]
 if data[0][col]!=stop:
  return None
 data[0][0]='!'
 return [''.join(r) for r in data]
xs=['ab']
alias=xs
n=0
while n<1:
 for s in ['qa','ab','ac','ad','ae','af','aq','áq','a']:
  alias[0]=s
  print(mark(xs,'q'),mark(xs,'a',0))
 n+=1
"#;
    let r = run(&clock, src, &|| false);
    assert_eq!(r.status, 1);
    assert_eq!(r.stdout, b"None None\nNone ['!b']\nNone ['!c']\nNone ['!d']\nNone ['!e']\nNone ['!f']\n['!q'] ['!q']\n['!q'] None\n");
    assert_eq!(r.stderr, b"IndexError: list index out of range\n");
}

#[test]
fn projected_misses_do_not_evict_each_other_by_rejected_character() {
    let clock = Clock::default();
    clock.end.set(Some(u64::MAX));
    let src = r#"
def rejected(src):
 rows=[list(row) for row in src]
 if rows[0][0]=='/':
  return False
 return True
n=0
ok=0
while n<1:
 for j in range(800):
  for s in ['t','h','v','z','b','/']:
   if rejected([s]):
    ok+=1
 n+=1
print(ok)
"#;
    let r = run(&clock, src, &|| false);
    assert_eq!(
        r.stdout,
        b"4000\n",
        "{}",
        String::from_utf8_lossy(&r.stderr)
    );
    assert_eq!(r.status, 0);
    assert_eq!(clock.turns.get(), 0);
}

#[test]
fn projected_values_used_beyond_the_comparison_remain_exact() {
    let clock = Clock::default();
    clock.end.set(Some(u64::MAX));
    let src = r#"
def peek(src):
 rows=[list(row) for row in src]
 x=rows[0][0]
 if x!='!':
  return x
 return '-'
def scan(rows,ch):
 a=[]
 result=[[],[],[],[],[],[],[],[],a,a]
 for i in range(1):
  if rows[0][i]==ch:
   a.append(i)
 return result
n=0
while n<1:
 for s in ['ba','ca','!b','aa','ac']:
  t=scan([s],'a')
  t[8].append(9)
  print(peek([s]),len(t[9]))
 n+=1
"#;
    let r = run(&clock, src, &|| false);
    assert_eq!(r.status, 0, "{}", String::from_utf8_lossy(&r.stderr));
    assert_eq!(r.stdout, b"b 1\nc 1\n- 1\na 2\na 2\n");
}

#[test]
fn dense_arithmetic_keeps_operand_order_views_and_errors() {
    let clock = Clock::default();
    clock.end.set(Some(u64::MAX));
    let r = run(
        &clock,
        r#"
import numpy as np
v=np.array([-2.,4.])
a=v.reshape(1,2)
b=(v**2+2*v)/4
c=np.maximum(1-v,v-1)
d=8/v
v[1]=9
print(b.tolist(),c.tolist(),d.tolist(),a.tolist())
print((np.minimum(1.5,v)**3).tolist())
print((v**np.array([3.,0.5])).tolist())
print((a+v).tolist())
"#,
        &|| false,
    );
    assert_eq!(r.status, 1);
    assert_eq!(
        r.stdout,
        b"[0.0, 6.0] [3.0, 3.0] [-4.0, 2.0] [[-2.0, 9.0]]\n[-8.0, 3.375]\n[-8.0, 3.0]\n",
        "{}",
        String::from_utf8_lossy(&r.stderr)
    );
    assert_eq!(r.stderr, b"ValueError: shape mismatch\n");
}

#[test]
fn subprocess_deadline_and_remaining_steps_are_inherited() {
    let c = Clock::default();
    c.end.set(Some(1));
    let r = run(
        &c,
        "import subprocess; subprocess.run(['python','-c','while True: pass']); print('continued')",
        &|| false,
    );
    assert_eq!(c.turns.get(), 1);
    assert_eq!(r.status, 1);
    assert!(r.stdout.is_empty());
    assert!(r.stderr.starts_with(b"TimeoutError: execution deadline"));
    let mut vm = Vm::new(Fs::default(), &|| false);
    vm.fs.cwd = "/work".into();
    vm.left = 40;
    let argv = vec![
        "python".into(),
        "-c".into(),
        "for i in range(100): print(i)".into(),
    ];
    let err = vm.child_python(command(&argv).unwrap(), None).unwrap_err();
    assert_eq!(err.kind(), "TimeoutError");
    assert_eq!(vm.left, 0);
}

#[test]
fn joined_rows_replay_only_written_cells_and_preserve_errors() {
    let c = Clock::default();
    c.end.set(Some(u64::MAX));
    let code = r#"
def update(src, col, replacement):
 data=[list(row) for row in src]
 data[0][col]='!'
 if data[0][col]!='!':
  return None
 data[1][col]=data[0][1]
 data[0][col]=replacement
 return [''.join(row) for row in data]
rows=['Ya','ba','xy']
alias=rows
n=0
i=0
x=0
while n<1:
 for i in range(2000):
  out=update(rows,x,'Y')
  out[0]='not shared'
 for first in ['Ya','Qa','Zb','áü','']:
  alias[0]=first
  alias[1]='j?'
  print(update(rows,x,'Y'),rows[0])
 n+=1
"#;
    let r = run(&c, code, &|| false);
    assert_eq!(r.stdout,"['Ya', 'a?', 'xy'] Ya\n['Ya', 'a?', 'xy'] Qa\n['Yb', 'b?', 'xy'] Zb\n['Yü', 'ü?', 'xy'] áü\n".as_bytes(),"{}",String::from_utf8_lossy(&r.stderr));
    assert_eq!(
        r.stderr,
        b"IndexError: list assignment index out of range\n"
    );
    assert_eq!(c.turns.get(), 0);
    let r = run(&c, &code.replace("range(2000)", "range(1000000)"), &|| {
        c.turns.get() > 0
    });
    assert_eq!(r.status, 130);
    assert!(r.writes.is_empty());
}

#[test]
fn joined_rows_respect_dynamic_shape_separator_and_observable_elements() {
    let c = Clock::default();
    c.end.set(Some(u64::MAX));
    let code = r#"
def render(xs, value):
 rows=[list(s) for s in xs]
 rows[0][0]=value
 return [''.join(v) for v in rows]
def visit(xs,sep):
 rows=[list(s) for s in xs]
 return [sep.join(v) for v in rows]
def use(xs,k):
 rows=[list(s) for s in xs]
 return [''.join(v) for v in rows if v[k]=='a']
i=0
while i<1:
 for a in [['a','bc'],['d'],['abc','d'],['xaa','z'],['a','c']]:
  v='ab'
  print(render(a,v),visit(a,'-'),use(a,0))
 v=4
 print(render(a,v))
 i+=1
"#;
    let r = run(&c, code, &|| false);
    assert_eq!(r.stdout,b"['ab', 'bc'] ['a', 'b-c'] ['a']\n['ab'] ['d'] []\n['abbc', 'd'] ['a-b-c', 'd'] ['abc']\n['abaa', 'z'] ['x-a-a', 'z'] []\n['ab', 'c'] ['a', 'c'] ['a']\n","{}",String::from_utf8_lossy(&r.stderr));
    assert_eq!(r.status, 1);
    assert!(r.stderr.starts_with(b"TypeError"));
}

#[test]
fn borrowed_projection_excludes_aliases_mutation_and_identity() {
    let c = Clock::default();
    c.end.set(Some(u64::MAX));
    let code = r#"
def find(rows,ch):
 return [[(i,0)] for i in range(2) if rows[i][0]==ch]
def overwrite(row,cell):
 row[0]=cell
 return row
def consume(rows,part):
 copy=[list(x) for x in rows]
 for i,j in part:
  copy[i][j]='!'
 return [''.join(v) for v in copy]
def save(rows,ch):
 return find(rows,ch)
i=0
rows=['aa','ab']
ch='a'
new=(1,1)
kept=[]
while i<3:
 for part in find(rows,ch):
  print(consume(rows,part))
 orig=save(rows,ch)
 a=find(rows,ch)
 b=find(rows,ch)
 for v in a:
  overwrite(v,new)
 kept.append(b)
 print(a[0][0],b[0][0],a is b,orig[0] is b[0])
 i+=1
kept[0][0].append(1)
print(len(kept[1][0]))
"#;
    let r = run(&c, code, &|| false);
    assert_eq!(r.status, 0, "{}", String::from_utf8_lossy(&r.stderr));
    let mut expected = b"['!a', 'ab']\n['aa', '!b']\n(1, 1) (0, 0) False False\n".repeat(3);
    expected.extend_from_slice(b"1\n");
    assert_eq!(r.stdout, expected);
}

#[test]
fn register_arguments_preserve_aliases_evaluation_order_and_unbound_reads() {
    let c = Clock::default();
    c.end.set(Some(u64::MAX));
    let code = r#"
def add(a,b,c,d):
 a.append(c)
 return b[0]+d
def side(x):
 print('effect')
 return x
def run_calls():
 n=0
 while n<1:
  for v in [4]:
   xs=[]
   a=add(xs,xs,v,v)
   print(a,xs)
   print(add(xs,xs,side(8),v))
   if n:
    missing=0
   print(add(xs,xs,missing,v))
  n+=1
run_calls()
"#;
    let r = run(&c, code, &|| false);
    assert_eq!(
        r.stdout,
        b"8 [4]\neffect\n8\n",
        "{}",
        String::from_utf8_lossy(&r.stderr)
    );
    assert_eq!(r.status, 1);
    assert!(
        r.stderr.starts_with(b"UnboundLocalError"),
        "{}",
        String::from_utf8_lossy(&r.stderr)
    );
}

#[test]
fn late_cell_dependencies_activate_only_on_stores_that_execute() {
    let c = Clock::default();
    c.end.set(Some(u64::MAX));
    let code = r#"
def edit(text,col):
 rows=[list(line) for line in text]
 held=rows[0][col]
 if rows[1][col]!='.':
  return None
 rows[1][col]=held
 return [''.join(r) for r in rows]
def list_store(text,col):
 rows=[list(line) for line in text]
 first=rows[0][col]
 values=[42]
 values[0]=first
 return values[0]
i=0
while i<1:
 for v in ['A','B','C','A']:
  col=0
  xs=[v,'?']
  print(edit(xs,col))
  xs[1]='.'
  print(edit(xs,col),list_store(xs,col))
 i+=1
"#;
    let r = run(&c, code, &|| false);
    assert_eq!(r.status, 0, "{}", String::from_utf8_lossy(&r.stderr));
    assert_eq!(
        r.stdout,
        b"None\n['A', 'A'] A\nNone\n['B', 'B'] B\nNone\n['C', 'C'] C\nNone\n['A', 'A'] A\n"
    );
}

#[test]
fn borrowed_descendants_survive_collection_without_reusing_stale_offsets() {
    let c = Clock::default();
    c.end.set(Some(u64::MAX));
    let code = r#"
def locate(xs,ch):
 return [[(i,0)] for i in range(3) if xs[i][0]==ch]
def tally(xs,coords):
 rows=[list(x) for x in xs]
 i=coords[0][0]
 return rows[i][0]
def mutate(xs,coords):
 rows=[list(x) for x in xs]
 for i,j in coords:
  rows[i][j]='?'
 coords[0]=(2,0)
 return rows[0][0]
def test():
 total=0
 n=0
 xs=['A','A','Z']
 while n<25000:
  for coords in locate(xs,'A'):
   if tally(xs,coords)=='A':
    total+=1
  for tmp in locate(xs,'A'):
   mutate(xs,tmp)
  n+=1
 return total
print(test())
"#;
    let r = run(&c, code, &|| false);
    assert_eq!(
        r.stdout,
        b"50000\n",
        "{}",
        String::from_utf8_lossy(&r.stderr)
    );
    assert_eq!(r.status, 0);
    assert!(c.turns.get() > 0);
}

#[test]
fn tuple_lookup_materializes_on_live_paths_and_keeps_the_original_elements() {
    let c = Clock::default();
    c.end.set(Some(u64::MAX));
    let code = r#"
def classify():
 known = {(4,2):0}
 j = 0
 total = 0
 while j < 6000:
  for row in [[4,2],[7,3],[5,1]]:
   key = tuple(row)
   if key in known:
    continue
   row[1]=9
   known[key]=key[1]
  for row in [[7,3],[0,1]]:
   item = tuple(row)
   if item not in known:
    continue
   row[0] = 42
   total += item[0]
  j+=1
 return (known[(7,3)],known[(5,1)],total)
print(classify())
"#;
    let o = run(&c, code, &|| false);
    assert_eq!(o.status, 0, "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(o.stdout, b"(3, 1, 42000)\n");
    assert!(c.turns.get() > 0);
}

#[test]
fn membership_keeps_loop_carried_keys_and_unhashable_errors() {
    let c = Clock::default();
    c.end.set(Some(u64::MAX));
    let body = r#"
def test(rows):
 seen={(3,4):1}
 j=0
 while j<2:
  for row in rows:
   key=tuple(row)
   if key in seen:
    continue
   seen[key]=2
  j+=1
 return key
print(test([[5,1],(3,4),[3,4]]))
"#;
    let o = run(&c, body, &|| false);
    assert_eq!(
        o.stdout,
        b"(3, 4)\n",
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );
    let r = run(&c, &format!("{body}\nprint(test([[[1],2]]))"), &|| false);
    assert_ne!(r.status, 0);
    assert!(
        String::from_utf8_lossy(&r.stderr).contains("TypeError"),
        "{}",
        String::from_utf8_lossy(&r.stderr)
    );
}

#[test]
fn short_and_full_projection_keys_preserve_types_aliases_and_collisions() {
    let c = Clock::default();
    c.end.set(Some(u64::MAX));
    let body = r#"
def apply(xs,args,shift):
 rows=[list(x) for x in xs]
 a,b=args[0]
 if a+shift < b:
  return rows[0][0]
 return rows[1][0]
def run_many():
 src=['x','y']
 shift=0
 score=0
 n=0
 while n<200:
  for i in range(80):
   args=[(i,4)]
   alias=args
   if apply(src,args,shift)=='x':
    score+=1
   alias[0]=(i,7)
   if apply(src,args,shift)=='x':
    score+=1
  n+=1
  shift=1-shift
 return score
print(run_many())
"#;
    let r = run(&c, body, &|| false);
    assert_eq!(
        r.stdout,
        b"2000\n",
        "{}",
        String::from_utf8_lossy(&r.stderr)
    );
    assert_eq!(r.status, 0);
}
