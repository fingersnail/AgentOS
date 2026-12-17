//! Test-side effects and clocks. No package or wire codec lives in this module.
use core_tools::{Output, Pages, Session, Stat, Timer, Workspace};
use serde_json::{Value, json};
use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::{Cell, RefCell},
    collections::BTreeMap,
    fs::File,
    os::unix::fs::FileExt,
    rc::Rc,
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
    time::{Duration, Instant},
};

struct Heap;
#[global_allocator]
static HEAP: Heap = Heap;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static TOTAL: AtomicUsize = AtomicUsize::new(0);
unsafe impl GlobalAlloc for Heap {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(l) };
        if !p.is_null() {
            let n = LIVE.fetch_add(l.size(), Relaxed) + l.size();
            PEAK.fetch_max(n, Relaxed);
            TOTAL.fetch_add(l.size(), Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        LIVE.fetch_sub(l.size(), Relaxed);
        unsafe { System.dealloc(p, l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        let q = unsafe { System.realloc(p, l, n) };
        if !q.is_null() {
            LIVE.fetch_sub(l.size(), Relaxed);
            PEAK.fetch_max(LIVE.fetch_add(n, Relaxed) + n, Relaxed);
            TOTAL.fetch_add(n, Relaxed);
        }
        q
    }
}

#[cfg(feature = "profile")]
unsafe extern "C" {
    fn __llvm_profile_reset_counters();
    fn __llvm_profile_write_file() -> i32;
}
pub fn measure<T>(call: impl FnOnce() -> T) -> (T, Value) {
    let profile = std::env::var_os("PROBE_INTERVAL").is_some();
    #[cfg(feature = "profile")]
    unsafe {
        __llvm_profile_reset_counters()
    };
    let start = LIVE.load(Relaxed);
    PEAK.store(start, Relaxed);
    TOTAL.store(0, Relaxed);
    let t = Instant::now();
    let reply = call();
    let elapsed = t.elapsed();
    #[cfg(feature = "profile")]
    if profile {
        unsafe { assert_eq!(__llvm_profile_write_file(), 0) }
    }
    let wall = elapsed.as_nanos() as u64;
    let allocated = TOTAL.load(Relaxed);
    let peak = PEAK.load(Relaxed);
    #[cfg(feature = "profile")]
    if profile {
        // The runtime also writes on exit. Preserve only the interval above.
        std::fs::copy(
            std::env::var("LLVM_PROFILE_FILE").unwrap(),
            "interval.profraw",
        )
        .unwrap();
    }
    (
        reply,
        json!({"start_live":start,"peak_extra":peak-start,"allocated":allocated,"wall_ns":wall}),
    )
}

#[derive(Default)]
pub struct Hooks {
    pub action: String,
    pub at: usize,
    polls: Cell<usize>,
    first_write_poll: Cell<Option<usize>>,
    cancel: Cell<bool>,
    signal: Cell<bool>,
    waits: Cell<usize>,
    now: Cell<u64>,
    pub log: RefCell<Vec<(String, String, usize)>>,
    pub db: Option<File>,
}
impl Hooks {
    pub fn event(&self, op: &str, p: &str, n: usize) {
        self.log.borrow_mut().push((op.into(), p.into(), n));
    }
    pub fn check(&self) -> bool {
        let n = self.polls.get() + 1;
        self.polls.set(n);
        if self.at == n {
            self.event("trigger", "", n);
            self.cancel.set(true);
        }
        self.cancel.get()
    }
    pub fn report(&self) -> Value {
        json!({"first_write_poll":self.first_write_poll.get(),"polls":self.polls.get(),"cancel":self.cancel.get(),"signal":self.signal.get(),
            "waits":self.waits.get(),"now":self.now.get(),"events":self.log.borrow().as_slice()})
    }
    pub fn new(action: String, at: usize, db: Option<File>) -> Rc<Self> {
        Rc::new(Self {
            action,
            at,
            db,
            ..Default::default()
        })
    }
}
impl Timer for Hooks {
    fn now_ns(&self) -> u64 {
        self.now.get()
    }
    fn unix_seconds(&self) -> Option<i64> {
        Some(1700000000)
    }
    fn wait_until_ns(&self, end: u64) {
        let n = self.waits.get() + 1;
        self.waits.set(n);
        self.event("wait", "", end as usize);
        self.now.set(if n == 1 { end / 2 } else { end });
        match self.action.as_str() {
            "interrupt" => self.signal.set(true),
            "stop-wait" => self.cancel.set(true),
            _ => (),
        }
    }
}
impl Pages for Hooks {
    fn size(&self) -> u64 {
        self.db.as_ref().unwrap().metadata().unwrap().len()
    }
    fn read_exact_at(&self, off: u64, to: &mut [u8]) -> Result<(), String> {
        self.db
            .as_ref()
            .unwrap()
            .read_exact_at(to, off)
            .map_err(|e| e.to_string())?;
        self.event("page", &off.to_string(), to.len());
        if self.action == "stop-page" && !self.cancel.get() {
            std::thread::sleep(Duration::from_millis(5));
            self.cancel.set(true);
        }
        Ok(())
    }
}

pub struct View {
    pub h: Rc<Hooks>,
    pub files: BTreeMap<String, (u16, Vec<u8>)>,
    pub dirs: BTreeMap<String, u16>,
    pub changes: Vec<String>,
}
impl Workspace for View {
    fn timer(&self) -> Option<&dyn Timer> {
        (self.h.action != "no-clock").then_some(self.h.as_ref())
    }
    fn interrupted(&self) -> bool {
        self.h.signal.get()
    }
    fn cancelled(&self) -> bool {
        self.h.check()
    }
    fn stat(&self, p: &str) -> Result<Option<Stat>, String> {
        self.h.event("stat", p, 0);
        if p == "/work/catalog" && self.h.db.is_some() {
            return Ok(Some(Stat {
                len: self.h.size() as usize,
                mode: 0o444,
                dir: false,
            }));
        }
        if let Some(&mode) = self.dirs.get(p) {
            return Ok(Some(Stat {
                dir: true,
                mode,
                len: 0,
            }));
        }
        Ok(self.files.get(p).map(|(mode, b)| Stat {
            dir: false,
            mode: *mode,
            len: b.len(),
        }))
    }
    fn snapshot(&self, p: &str) -> Result<Option<Rc<dyn Pages>>, String> {
        if p == "/work/catalog" && self.h.db.is_some() {
            self.h.event("snapshot", p, self.h.size() as usize);
            return Ok(Some(self.h.clone()));
        }
        Ok(None)
    }
    fn read(&self, p: &str) -> Result<Vec<u8>, String> {
        self.h.event("attempt", p, 0);
        let b = &self.files.get(p).ok_or("unexpected read")?.1;
        self.h.event("read", p, b.len());
        if self.h.action == "slow-read" {
            std::thread::sleep(Duration::from_millis(5));
            self.h.cancel.set(true);
        }
        Ok(b.clone())
    }
    fn list(&self, p: &str) -> Result<Vec<String>, String> {
        self.h.event("list", p, 0);
        let prefix = format!("{p}/");
        Ok(self
            .files
            .keys()
            .filter_map(|x| x.strip_prefix(&prefix))
            .filter(|x| !x.contains('/'))
            .map(String::from)
            .collect())
    }
    fn write(&mut self, p: &str, data: &[u8], mode: u16) -> Result<(), String> {
        if self.h.action == "fail-second" && self.changes.len() == 1 {
            self.h.event("reject", p, data.len());
            return Err("injected write failure".into());
        }
        if self.changes.is_empty() {
            self.h.first_write_poll.set(Some(self.h.polls.get()));
        }
        self.h.event("write", p, data.len());
        self.changes.push(p.into());
        self.files.insert(p.into(), (mode, data.into()));
        Ok(())
    }
    fn mkdir(&mut self, p: &str, m: u16) -> Result<(), String> {
        self.h.event("mkdir", p, 0);
        self.dirs.insert(p.into(), m);
        Ok(())
    }
    fn chmod(&mut self, p: &str, m: u16) -> Result<(), String> {
        self.h.event("chmod", p, 0);
        self.files.get_mut(p).ok_or("missing")?.0 = m;
        Ok(())
    }
    fn remove(&mut self, p: &str) -> Result<(), String> {
        self.h.event("remove", p, 0);
        self.files.remove(p).ok_or("missing")?;
        Ok(())
    }
}
pub fn execute(
    fs: &mut View,
    cwd: &str,
    argv: &[String],
    stdin: &[u8],
    env: BTreeMap<String, String>,
) -> (Output, Value) {
    let mut s = Session::new(cwd).unwrap();
    s.env = env;
    measure(|| s.run(fs, argv, stdin))
}
