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
}
impl Timer for Clock {
    fn now_ns(&self) -> u64 {
        self.turns.get()
    }
    fn wait_until_ns(&self, _: u64) {
        panic!()
    }
    fn deadline_ns(&self) -> Option<u64> {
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
const LOOP: &str = "i=0\nwhile i<1200000:\n i+=1\nprint(i)";
#[test]
fn only_timed_native_commands_can_span_quanta() {
    let c = Clock::default();
    assert_eq!(
        run(&c, LOOP, &|| false).stderr,
        b"TimeoutError: instruction limit\n"
    );
    c.end.set(Some(30_000_000_000));
    let got = run(&c, LOOP, &|| false);
    assert_eq!(got.stdout, b"1200000\n");
    assert!(c.turns.get() > 1);
    let before = c.turns.get();
    let wire =
        serde_json::to_vec(&serde_json::json!({"v":1,"argv":["python","-c",LOOP],"cwd":"/work"}))
            .unwrap();
    let reply: serde_json::Value =
        serde_json::from_slice(&invoke_timed(&wire, &|| false, Some(&c)).unwrap()).unwrap();
    assert_eq!(
        decode(reply["stderr_b64"].as_str().unwrap()).unwrap(),
        b"TimeoutError: instruction limit\n"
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
    assert_ne!(run(&c, MANY, &|| false).status, 0);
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
