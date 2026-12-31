//! Exercise the native ABI with real independent worker threads in unit tests.
//! Only the guest activity provider is used in production.
extern crate std;
use super::*;
use core::{
    cell::{Cell, RefCell},
    num::NonZeroU32,
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};
use wagent_native_protocol::{ChildActivities, ChildError, ChildTask};

#[derive(Default)]
struct Scheduler {
    next: Cell<u32>,
    jobs: RefCell<BTreeMap<NonZeroU32, (Arc<AtomicBool>, thread::JoinHandle<NativeResponse>)>>,
    peak: Cell<usize>,
    reaped: Cell<u32>,
    stopped: Cell<u32>,
    fail: Cell<bool>,
}
impl Timer for Scheduler {
    fn now_ns(&self) -> u64 {
        0
    }
    fn wait_until_ns(&self, _: u64) {}
    fn child_activities(&self) -> Option<&dyn ChildActivities> {
        Some(self)
    }
}
impl ChildActivities for Scheduler {
    fn submit(&self, task: ChildTask) -> Result<NonZeroU32, ChildError> {
        let mut jobs = self.jobs.borrow_mut();
        if self.fail.get() && !jobs.is_empty() {
            return Err(ChildError::Limit);
        }
        let pid = NonZeroU32::new(self.next.get() + 2).unwrap();
        self.next.set(self.next.get() + 1);
        let stop = Arc::new(AtomicBool::new(false));
        let token = stop.clone();
        let join = thread::spawn(move || {
            task(Context {
                pid: Some(pid),
                cancelled: &|| token.load(Ordering::Acquire),
                ..Default::default()
            })
        });
        jobs.insert(pid, (stop, join));
        self.peak.set(self.peak.get().max(jobs.len()));
        Ok(pid)
    }
    fn cancel(&self, id: NonZeroU32) {
        self.stopped.set(self.stopped.get() + 1);
        self.jobs.borrow()[&id].0.store(true, Ordering::Release);
    }
    fn reap(&self, id: NonZeroU32) -> Result<NativeResponse, ChildError> {
        let (_, task) = self.jobs.borrow_mut().remove(&id).unwrap();
        self.reaped.set(self.reaped.get() + 1);
        task.join().map_err(|_| ChildError::Failed)
    }
}
fn invoke_pool(src: &str, clock: Option<&Scheduler>, cancel: &dyn Fn() -> bool) -> NativeResponse {
    let req = NativeRequest {
        v: 1,
        cwd: "/work".into(),
        argv: vec!["python3".into(), "-c".into(), src.into()],
        files: BTreeMap::from([(
            "/work/suffix".into(),
            NativeFile {
                data: b"ok".to_vec(),
                mode: 0o600,
            },
        )]),
        ..Default::default()
    };
    invoke_native(
        req,
        Context {
            timer: clock.map(|s| s as &dyn Timer),
            cancelled: cancel,
            pid: NonZeroU32::new(1),
            snapshot: None,
        },
    )
    .unwrap()
}
#[test]
fn distinct_children_reap_once_even_when_read_out_of_order() {
    let s = Scheduler::default();
    let r = invoke_pool(
        r#"
import os
from concurrent.futures import ProcessPoolExecutor
factor=3
def worker(x, salt):
    with open('suffix','rb') as f:
        return (os.getpid(), x*factor, (salt+f.read()).hex())
with ProcessPoolExecutor(2) as p:
    first=p.submit(worker,11,b'q')
    other=p.submit(worker,7,b'!')
    print(other.result(),other.result())
    print(dict(zip(('pid','value','suffix'),first.result())))
    print(p.submit(abs,-13).result())
print(os.getpid())
"#,
        Some(&s),
        &|| false,
    );
    assert_eq!(r.status, 0, "{}", String::from_utf8_lossy(&r.stderr));
    assert_eq!(r.stdout,b"(3, 21, '216f6b') (3, 21, '216f6b')\n{'pid': 2, 'value': 33, 'suffix': '716f6b'}\n13\n1\n");
    assert_eq!((s.peak.get(), s.reaped.get(), s.stopped.get()), (2, 3, 0));
    assert!(s.jobs.borrow().is_empty());
}
#[test]
fn result_exception_does_not_restart_or_abandon_siblings() {
    let s = Scheduler::default();
    let r = invoke_pool(
        r#"
from concurrent.futures import ProcessPoolExecutor
def check(x):
    if x<0:
        raise ValueError('negative')
    return x*2
with ProcessPoolExecutor(max_workers=1) as pool:
    bad=pool.submit(check,-1)
    good=pool.submit(check,8)
for i in range(2):
    try:
        bad.result()
    except ValueError as exc:
        print(str(exc))
print(good.result())
try:
    pool.submit(check,3)
except RuntimeError:
    print('closed')
"#,
        Some(&s),
        &|| false,
    );
    assert_eq!(r.status, 0, "{}", String::from_utf8_lossy(&r.stderr));
    assert_eq!(r.stdout, b"negative\nnegative\n16\nclosed\n");
    assert_eq!((s.peak.get(), s.reaped.get()), (1, 2));
    assert!(s.jobs.borrow().is_empty());
}
#[test]
fn unavailable_rejected_and_cancelled_children_never_run_inline() {
    let src = "from concurrent.futures import ProcessPoolExecutor\nwith ProcessPoolExecutor(2) as p:\n    a=p.submit(abs,-3)\n    b=p.submit(abs,-4)\n    print(a.result(),b.result())";
    let missing = invoke_pool(src, None, &|| false);
    assert_eq!(missing.status, 1);
    assert!(missing.stderr.starts_with(b"NotImplementedError:"));
    assert!(missing.stdout.is_empty());
    let s = Scheduler::default();
    s.fail.set(true);
    let r = invoke_pool(src, Some(&s), &|| false);
    assert_eq!(r.status, 1);
    assert!(r.stderr.starts_with(b"RuntimeError:"));
    assert!(s.jobs.borrow().is_empty());
    assert_eq!(s.reaped.get(), 1);
    let s = Scheduler::default();
    let r = invoke_pool(src, Some(&s), &|| s.next.get() == 2);
    assert_eq!(r.status, 130);
    assert!(r.stdout.is_empty());
    assert!(s.jobs.borrow().is_empty());
    assert_eq!((s.stopped.get(), s.reaped.get()), (2, 2));
}

#[test]
fn a_new_pool_does_not_transfer_old_futures_or_lose_errors() {
    let s = Scheduler::default();
    let r = invoke_pool(
        r#"
from concurrent.futures import ProcessPoolExecutor
def square(x):
    return x*x
def unavailable():
    return handles[0].result()
def stop():
    raise SystemExit(7)
for j in range(2):
    with ProcessPoolExecutor(2) as pool:
        handles=[pool.submit(square,i) for i in range(4)]
        print([f.result() for f in handles])
with ProcessPoolExecutor() as pool:
    try:
        pool.submit(unavailable).result()
    except TypeError:
        print('inaccessible')
    try:
        pool.submit(stop).result()
    except SystemExit as exc:
        print(exc.code)
"#,
        Some(&s),
        &|| false,
    );
    assert_eq!(r.status, 0, "{}", String::from_utf8_lossy(&r.stderr));
    assert_eq!(r.stdout, b"[0, 1, 4, 9]\n[0, 1, 4, 9]\ninaccessible\n7\n");
    assert_eq!(s.reaped.get(), 10);
    assert!(s.jobs.borrow().is_empty());
}

#[test]
fn child_snapshot_never_publishes_unconfirmed_writes() {
    let s = Scheduler::default();
    let result = invoke_pool(
        r#"
from concurrent.futures import ProcessPoolExecutor
def edit():
    with open('suffix','w') as f:
        f.write('changed')
    return 5
with ProcessPoolExecutor() as pool:
    try:
        print(pool.submit(edit).result())
    except NotImplementedError:
        print(open('suffix').read())
try:
    dict([('key',)])
except ValueError:
    print('malformed')
"#,
        Some(&s),
        &|| false,
    );
    assert_eq!(
        result.status,
        0,
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(result.stdout, b"ok\nmalformed\n");
    assert!(result.writes.is_empty());
    assert_eq!(s.reaped.get(), 1);
}

#[test]
fn subprocess_uses_guest_activities_and_reaps_on_cancel() {
    let s = Scheduler::default();
    let r = invoke_pool(
        r#"
import subprocess as sp
print(sp.run(['echo','-n','x y'],text=True,capture_output=True).stdout)
print(sp.run(['false']).returncode)
"#,
        Some(&s),
        &|| false,
    );
    assert_eq!(r.status, 0, "{}", String::from_utf8_lossy(&r.stderr));
    assert_eq!(r.stdout, b"x y\n1\n");
    assert_eq!((s.reaped.get(), s.stopped.get()), (2, 0));
    let r = invoke_pool(
        "import subprocess; subprocess.run(['true']); print('continued')",
        Some(&s),
        &|| s.next.get() > 2,
    );
    assert_eq!(r.status, 130);
    assert!(r.stdout.is_empty());
    assert_eq!((s.reaped.get(), s.stopped.get()), (3, 1));
    assert!(s.jobs.borrow().is_empty());
}

#[test]
fn subprocess_checked_failure_survives_a_worker_boundary() {
    let s = Scheduler::default();
    let r = invoke_pool(
        r#"
import subprocess
from concurrent.futures import ProcessPoolExecutor
def worker():
    subprocess.run(['false'],check=True,capture_output=True)
with ProcessPoolExecutor(1) as pool:
    try: pool.submit(worker).result()
    except subprocess.CalledProcessError as e:
        print(e.cmd[0],e.returncode,e.stdout==b'',e.stderr==b'')
"#,
        Some(&s),
        &|| false,
    );
    assert_eq!(r.status, 0, "{}", String::from_utf8_lossy(&r.stderr));
    assert_eq!(r.stdout, b"false 1 True True\n");
    assert_eq!(s.reaped.get(), 1);
}
