//! A job owns its dispatch stack across scheduler suspensions. A shell
//! command reserves an entry before PATH lookup and identifies its actual
//! handler only after resolution. Unresolved calls cannot count as executed.
use super::*;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const MAX_CALLS: usize = 256;

/// Optional diagnostics stay out of the dispatch tree and tool response.
/// Pinned readers retain the opening call id, even across a nested command.
#[cfg(feature = "observation")]
pub trait Recorder: Send + Sync {
    fn record(&self, call: usize, kind: &'static str, data: Value);
    /// Preserve the producer's exact JSON line including its LF. Refusal
    /// invalidates the observation, never the interpreter's result.
    fn language_frame(&self, call: usize, pid: u32, raw: &[u8]) -> bool;
    fn finish(&self) -> Value;
}

#[cfg(feature = "observation")]
#[derive(Clone)]
pub struct Observation {
    sink: alloc::sync::Arc<dyn Recorder>,
    call: usize,
}

#[cfg(feature = "observation")]
impl Observation {
    pub fn record(&self, kind: &'static str, data: Value) {
        self.sink.record(self.call, kind, data);
    }
    pub(super) fn language_frame(&self, pid: u32, raw: &[u8]) -> bool {
        self.sink.language_frame(self.call, pid, raw)
    }
    pub fn digest(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }
}

// The worker's timer and cancellation predicate borrow the workspace
// throughout make. Buffer just the ordered events until those borrows end.
#[derive(Default)]
pub(super) struct Recipes {
    events: Vec<wagent_native_build::RecipeEvent>,
    overflow: bool,
}

impl Recipes {
    pub fn record(&mut self, event: wagent_native_build::RecipeEvent) {
        if self.events.len() < 2 * MAX_CALLS {
            self.events.push(event);
        } else {
            self.overflow = true;
        }
    }
    pub fn append(self, log: &mut DispatchLog) {
        use wagent_native_build::RecipeEvent::*;
        for event in self.events {
            match event {
                Enter(name) => {
                    log.enter();
                    log.resolve(name, "build");
                }
                Return(status) => log.finish(status),
            }
        }
        if self.overflow {
            log.incomplete();
        }
    }
}

#[derive(Default)]
struct Call {
    id: usize,
    parent: Option<usize>,
    route: &'static str,
    tool: String,
    status: Option<i32>,
    argv: Option<(usize, String)>,
    rejection: Option<&'static str>,
}

// This side record is opt-in even on audited boots. Never put variable
// clocks into the call tree or disclose directory names to the serial log.
const MAX_DIRECTORY_TIMES: usize = 32;

fn digest(value: &[u8]) -> String {
    format!("{:x}", Sha256::digest(value))
}

struct DirectoryTimes {
    view: String,
    remaining: usize,
    complete: bool,
    listings: Vec<Value>,
}

// Keep a listing local until ls succeeds. An error can discard a partially
// formatted buffer, including directory rows that never reached stdout.
pub(super) struct Listing {
    limit: usize,
    entries: Option<Vec<Value>>,
}

impl Listing {
    pub fn directory(
        &mut self,
        parent: Option<&str>,
        name: &str,
        path: &str,
        mode: u16,
        modified: u64,
        format: &str,
        span: core::ops::Range<usize>,
    ) {
        let Some(entries) = &mut self.entries else {
            return;
        };
        if entries.len() == self.limit {
            // Do not retain a prefix that may be mistaken for a complete list.
            self.entries = None;
            return;
        }
        entries.push(json!({
            "parent_sha256":parent.map(|p| digest(p.as_bytes())),
            "name_sha256":digest(name.as_bytes()), "path_sha256":digest(path.as_bytes()),
            "mode":mode, "modified":modified, "format":format,
            "offset":span.start, "length":span.len()
        }));
    }
}

pub struct DispatchLog {
    directory_times: Option<alloc::boxed::Box<DirectoryTimes>>,
    #[cfg(feature = "observation")]
    recorder: Option<alloc::sync::Arc<dyn Recorder>>,
    source: Option<String>,
    children: Vec<u32>,
    calls: Vec<Call>,
    stack: Vec<usize>,
    // Keep actual return positions, including sibling calls in pipelines.
    events: Vec<(usize, bool)>,
    complete: bool,
    suspended: bool,
}

impl DispatchLog {
    #[cfg(feature = "observation")]
    pub fn observe(mut self, recorder: alloc::sync::Arc<dyn Recorder>) -> Self {
        self.recorder = Some(recorder);
        self
    }
    #[cfg(feature = "observation")]
    pub fn observation(&self) -> Option<Observation> {
        Some(Observation {
            sink: self.recorder.clone()?,
            call: *self.stack.last()?,
        })
    }
    /// The trusted runtime supplies the view used for FileTimeTarget::Path.
    /// Call only on explicitly untimed, isolated single-shot jobs.
    pub fn audit_directory_times(&mut self, view: &str) {
        self.directory_times = Some(alloc::boxed::Box::new(DirectoryTimes {
            view: digest(view.as_bytes()),
            remaining: MAX_DIRECTORY_TIMES,
            complete: true,
            listings: Vec::new(),
        }));
    }
    pub(super) fn listing(&self) -> Option<Listing> {
        let times = self.directory_times.as_ref()?;
        times.complete.then(|| Listing {
            limit: times.remaining,
            entries: Some(Vec::new()),
        })
    }
    pub(super) fn listed(&mut self, listing: Listing, now: Option<u64>, stdout: &[u8]) {
        let Some(times) = self.directory_times.as_mut() else {
            return;
        };
        let (Some(entries), Some(now), Some(call)) = (listing.entries, now, self.stack.last())
        else {
            times.complete = false;
            return;
        };
        if !entries.is_empty() {
            times.remaining -= entries.len();
            times.listings.push(json!({
                "call":call, "now":now, "entries":entries,
                "bytes":stdout.len(), "sha256":digest(stdout)
            }));
        }
    }
    pub fn new(source: &str) -> Self {
        Self::root(Some(source), "bash", "core")
    }
    /// Background scripts resume from tokens. The parent ticket and PID
    /// bind their observations without reconstructing source bytes.
    pub fn child(pid: u32) -> Option<Self> {
        (2..18)
            .contains(&pid)
            .then(|| Self::root(None, "child", "workspace"))
    }
    pub fn spawned(&mut self, pid: u32) {
        if self.children.len() < 16 {
            self.children.push(pid);
        } else {
            self.incomplete();
        }
    }
    /// These operations run inside an already selected package. There
    /// is no shell argv to hash, and no new command lookup.
    pub fn begin_task(&mut self) {
        self.enter();
        self.resolve("native.task", "workspace");
    }
    pub fn begin_wait(&mut self) {
        self.enter();
        self.resolve("wait", "core");
    }
    /// Control requests act on a live worker ticket. They have their own
    /// input digest and do not execute another shell.
    pub fn terminal(source: &str, operation: &str) -> Option<Self> {
        let name = match operation {
            "poll" => "terminal.poll",
            "join" => "terminal.join",
            "interrupt" => "terminal.interrupt",
            "send" => "terminal.send",
            "eof" => "terminal.eof",
            _ => return None,
        };
        Some(Self::root(Some(source), name, "workspace"))
    }
    fn root(source: Option<&str>, name: &str, route: &'static str) -> Self {
        let mut log = Self {
            directory_times: None,
            #[cfg(feature = "observation")]
            recorder: None,
            source: source.map(|s| format!("{:x}", Sha256::digest(s.as_bytes()))),
            children: Vec::new(),
            calls: Vec::new(),
            stack: Vec::new(),
            events: Vec::new(),
            complete: true,
            suspended: false,
        };
        log.enter();
        log.resolve(name, route);
        log
    }
    pub(crate) fn incomplete(&mut self) {
        self.complete = false;
    }
    pub(crate) fn enter(&mut self) {
        if !self.complete || self.calls.len() >= MAX_CALLS {
            self.incomplete();
            return;
        }
        let id = self.calls.len();
        self.calls.push(Call {
            id,
            parent: self.stack.last().copied(),
            ..Default::default()
        });
        self.stack.push(id);
        self.events.push((id, true));
    }
    pub(crate) fn command(&mut self, argv: &[String]) {
        self.enter();
        if self.complete {
            // Bind the post-expansion words before an input buffer is consumed.
            // Length framing distinguishes empty words and argument boundaries.
            let mut h = Sha256::new();
            h.update(b"native-argv-v1\0");
            for arg in argv {
                h.update((arg.len() as u64).to_le_bytes());
                h.update(arg.as_bytes());
            }
            self.calls.last_mut().unwrap().argv = Some((argv.len(), format!("{:x}", h.finalize())));
        }
    }
    pub(crate) fn rejected(&mut self, reason: &'static str) {
        if self.complete
            && let Some(&id) = self.stack.last()
        {
            self.calls[id].rejection = Some(reason);
        }
    }
    pub(crate) fn resolve(&mut self, tool: &str, route: &'static str) {
        if self.complete
            && let Some(&id) = self.stack.last()
        {
            self.calls[id].tool = tool.into();
            self.calls[id].route = route;
        }
    }
    pub fn finish(&mut self, status: i32) {
        if self.complete {
            if let Some(id) = self.stack.pop() {
                let call = &mut self.calls[id];
                call.status = Some(status);
                self.events.push((id, false));
            } else {
                self.incomplete();
            }
        }
    }
    pub(crate) fn suspend(&mut self) {
        self.suspended = true;
    }
    pub(crate) fn wake(&mut self, status: i32) {
        if core::mem::take(&mut self.suspended) {
            self.finish(status);
        }
    }
    pub fn close(mut self, status: i32) -> Value {
        // A cancelled child may never resume its script. Only the suspended
        // builtin inherits that terminal status, never an arbitrary open call.
        self.wake(status);
        self.finish(status);
        let mut events = Vec::new();
        for (id, enter) in self.events {
            let call = &self.calls[id];
            if !enter {
                events.push(json!({"kind":"return","id":id,"status":call.status}));
                continue;
            }
            let mut event = json!({
                "kind":"enter", "id":call.id, "parent":call.parent, "attempt":1,
                "route":call.route, "tool":call.tool, "interface":"workspace",
                "implemented":!call.route.is_empty() && !matches!(call.status, Some(126 | 127) | None),
            });
            if let Some((argc, digest)) = &call.argv {
                event["argc"] = json!(argc);
                event["argv_sha256"] = json!(digest);
            }
            if let Some(reason) = call.rejection {
                event["resolution"] = reason.into();
            }
            events.push(event);
        }
        let mut result =
            json!({"events":events, "complete":self.complete && self.stack.is_empty()});
        if let Some(times) = self.directory_times {
            let valid = times.complete && self.complete && self.stack.is_empty();
            if !valid || !times.listings.is_empty() {
                result["directory_times"] = json!({
                    "v":1, "complete":valid, "view_sha256":times.view,
                    "source":"file_times.path", "clock":"file_time_origin+monotonic",
                    "zone":"UTC", "listings":times.listings
                });
            }
        }
        if let Some(digest) = self.source {
            result["command_sha256"] = digest.into();
        }
        if !self.children.is_empty() {
            result["child_pids"] = json!(self.children);
        }
        #[cfg(feature = "observation")]
        if let Some(recorder) = self.recorder {
            let mut observation = recorder.finish();
            if !self.complete
                || !self.stack.is_empty()
                || alloc::sync::Arc::strong_count(&recorder) != 1
            {
                observation["complete"] = false.into();
            }
            result["observation"] = observation;
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capture(src: &str) -> Value {
        let mut fs = Memory {
            log: Some(DispatchLog::new(src)),
            ..Default::default()
        };
        fs.dirs.insert("/".into(), 0o755);
        let script = Script::bash_group(Session::new("/").unwrap(), src).unwrap();
        let Step::Done(_, output) = script.advance(&mut fs) else {
            panic!("unexpected suspension")
        };
        fs.log.take().unwrap().close(output.status)
    }

    #[test]
    fn directory_times_are_local_to_the_actual_completed_listing() {
        struct Clock;
        impl Timer for Clock {
            fn now_ns(&self) -> u64 {
                0
            }
            fn unix_seconds(&self) -> Option<i64> {
                Some(60)
            }
            fn wait_until_ns(&self, _: u64) {}
        }
        let run = |src: &str, enabled: bool, clock: bool| {
            let mut log = DispatchLog::new(src);
            if enabled {
                log.audit_directory_times("test view");
            }
            let mut fs = Memory {
                log: Some(log),
                caps: protocol::Context {
                    timer: clock.then_some(&Clock as &dyn Timer),
                    ..Default::default()
                },
                ..Default::default()
            };
            for path in ["/", "/one", "/two", "/one/private", "/two/private"] {
                fs.dirs.insert(path.into(), 0o755);
            }
            fs.dirs.insert("/locked".into(), 0o100);
            let script = Script::bash_group(Session::new("/").unwrap(), src).unwrap();
            let Step::Done(_, out) = script.advance(&mut fs) else {
                panic!()
            };
            (out.stdout, fs.log.take().unwrap().close(out.status))
        };
        let src = "ls -l /one /two";
        let (bytes, mut enabled) = run(src, true, true);
        let (baseline, original) = run(src, false, true);
        assert_eq!(bytes, baseline);
        let data = enabled
            .as_object_mut()
            .unwrap()
            .remove("directory_times")
            .unwrap();
        assert_eq!(enabled, original);
        assert_eq!(data["complete"], true);
        assert_eq!(data["view_sha256"], digest(b"test view"));
        assert!(!data.to_string().contains("private"));
        let listing = &data["listings"][0];
        assert_eq!(listing["sha256"], digest(&bytes));
        assert_eq!(listing["call"], 1);
        assert_eq!(listing["now"], 60);
        for (i, parent) in ["/one", "/two"].iter().enumerate() {
            let entry = &listing["entries"][i];
            assert_eq!(entry["parent_sha256"], digest(parent.as_bytes()));
            assert_eq!(entry["name_sha256"], digest(b"private"));
            assert_eq!(
                entry["path_sha256"],
                digest(format!("{parent}/private").as_bytes())
            );
            let start = entry["offset"].as_u64().unwrap() as usize;
            assert_eq!(entry["modified"], 0);
            assert_eq!(entry["format"], "%b %e %H:%M");
            assert_eq!(
                &bytes[start..start + entry["length"].as_u64().unwrap() as usize],
                b"Jan  1 00:00"
            );
        }
        let failed = run("ls -la /locked", true, true).1;
        assert_eq!(failed["events"][2]["status"], 1);
        assert!(failed.get("directory_times").is_none());
        assert!(
            run("ls /one", true, true)
                .1
                .get("directory_times")
                .is_none()
        );
        assert_eq!(
            run(src, true, false).1["directory_times"]["complete"],
            false
        );
        let multi = run("ls -ld /one; ls -ld /two", true, true).1;
        assert_eq!(multi["directory_times"]["listings"][1]["call"], 2);
        assert!(multi["directory_times"]["listings"][0]["entries"][0]["parent_sha256"].is_null());
        let at_limit = format!("ls -ld{}", " /one".repeat(MAX_DIRECTORY_TIMES));
        assert_eq!(
            run(&at_limit, true, true).1["directory_times"]["complete"],
            true
        );
        let over = format!("{at_limit} /two");
        let (out, overflow) = run(&over, true, true);
        assert_eq!(overflow["directory_times"]["complete"], false);
        assert_eq!(overflow["complete"], true);
        assert_eq!(out, run(&over, false, true).0);
    }

    #[test]
    fn a_child_has_a_separate_stack_without_a_synthetic_source_digest() {
        let mut parent = DispatchLog::new("true & wait");
        parent.spawned(2);
        parent.enter();
        parent.resolve("wait", "core");
        let mut child = DispatchLog::child(2).unwrap();
        child.enter();
        child.resolve("true", "core");
        child.finish(0);
        let trace = child.close(0);
        assert_eq!(trace["events"][1]["tool"], "true");
        assert!(trace.get("command_sha256").is_none());
        assert!(DispatchLog::child(18).is_none());
        parent.finish(0);
        let trace = parent.close(0);
        assert_eq!(trace["child_pids"], json!([2]));
        assert_eq!(trace["events"][1]["tool"], "wait");
    }

    #[test]
    fn suspended_commands_return_once_on_completion_or_cancellation() {
        use core::cell::Cell;
        for cmd in ["wait 42", "sleep 1"] {
            for cancel in [false, true] {
                let stopped = Cell::new(false);
                let cancelled = || stopped.get();
                let mut fs = Memory {
                    log: Some(DispatchLog::new(cmd)),
                    child: Some((42, false)),
                    caps: protocol::Context {
                        cancelled: &cancelled,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                fs.dirs.insert("/".into(), 0o755);
                let script = Script::bash_group(Session::new("/").unwrap(), cmd).unwrap();
                let Step::Sleep { script, .. } = script.advance(&mut fs) else {
                    panic!()
                };
                let log = fs.log.as_ref().unwrap();
                assert_eq!(log.calls.len(), 2, "{cmd} must be visible while waiting");
                assert!(log.calls[1].status.is_none(), "{cmd} ended before wakeup");
                fs.child = Some((42, true));
                stopped.set(cancel);
                let Step::Done(_, result) = script.advance(&mut fs) else {
                    panic!()
                };
                if cancel {
                    assert_eq!(result.status, 130);
                }
                let trace = fs.log.take().unwrap().close(result.status);
                let events = trace["events"].as_array().unwrap();
                assert_eq!(trace["complete"], true);
                assert_eq!(events.len(), 4);
                assert_eq!(events[1]["tool"], cmd.split_once(' ').unwrap().0);
                assert_eq!(
                    events[2],
                    json!({"kind":"return","id":1,"status":result.status})
                );
            }
        }
    }

    #[test]
    fn terminal_controls_bind_their_own_input_without_relaunching_bash() {
        assert!(DispatchLog::terminal("", "open").is_none());
        let sent = DispatchLog::terminal("secret", "send").unwrap().close(0);
        let poll = DispatchLog::terminal("", "poll").unwrap().close(0);
        assert_eq!(sent["events"][0]["tool"], "terminal.send");
        assert_ne!(sent["command_sha256"], poll["command_sha256"]);
        assert_eq!(poll["events"][0]["route"], "workspace");
        assert!(!sent.to_string().contains("secret"));
    }

    #[test]
    fn scheduled_make_children_preserve_ignored_errors_and_omit_unselected_rules() {
        let detail = capture(
            "cat >Makefile <<'EOF'\nall:\n\t-@false\n\t@echo private\nother:\n\t@true\nEOF\nmake all",
        );
        let events = detail["events"].as_array().unwrap();
        let names = events
            .iter()
            .filter_map(|e| e["tool"].as_str())
            .collect::<Vec<_>>();
        assert_eq!(names, ["bash", "cat", "make", "false", "echo"], "{detail}");
        assert_eq!(events[4]["parent"], events[3]["id"]);
        assert_eq!(events[4]["route"], "build");
        assert_eq!(events[5]["status"], 1);
        assert_eq!(events[8]["status"], 0);
        assert_eq!(detail["complete"], true);
        assert!(!detail.to_string().contains("private"));
    }

    #[test]
    fn expanded_argv_is_bound_without_recording_the_words_or_workspace_paths() {
        let detail = capture(
            "v=secret; echo $v; echo 'secret'; echo sec ret; ./secret; PATH=/bin; file secret",
        );
        let calls = detail["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["kind"] == "enter")
            .collect::<Vec<_>>();
        assert_eq!(calls[1]["argc"], 2);
        assert_eq!(calls[1]["argv_sha256"].as_str().unwrap().len(), 64);
        assert_eq!(calls[1]["argv_sha256"], calls[2]["argv_sha256"]);
        assert_ne!(calls[1]["argv_sha256"], calls[3]["argv_sha256"]);
        assert_eq!(calls[4]["tool"], "lookup");
        assert_eq!(calls[5]["tool"], "file");
        for e in &calls[4..] {
            assert_eq!(e["resolution"], "not-found");
            assert_eq!(e["implemented"], false);
        }
        assert!(!detail.to_string().contains("secret"));
    }

    #[test]
    fn inspection_records_the_actual_search_and_short_circuit() {
        let detail = capture(
            "touch start; PATH=/usr/bin:/bin; file start && echo skipped; PATH=/native/bin:/bin; file start",
        );
        let events = detail["events"].as_array().unwrap();
        let files = events
            .iter()
            .filter(|e| e["tool"] == "file")
            .collect::<Vec<_>>();
        assert_eq!(files.len(), 2, "{detail}");
        assert!(!events.iter().any(|e| e["tool"] == "echo"));
        assert_eq!(files[0]["argv_sha256"], files[1]["argv_sha256"]);
        assert_eq!(files[0]["implemented"], false);
        assert_eq!(files[0]["resolution"], "not-found");
        assert_eq!(files[1]["route"], "core");
        assert_eq!(files[1]["implemented"], true);
        assert_eq!(events[4]["status"], 127);
        assert_eq!(events[6]["status"], 0);
    }

    #[test]
    fn actual_calls_are_nested_and_skipped_commands_and_private_args_are_absent() {
        let detail = capture("false && uname; bash -c 'echo private-value | tr a-z A-Z'; true");
        assert_eq!(detail["complete"], true);
        let events = detail["events"].as_array().unwrap();
        let calls = events
            .iter()
            .filter(|e| e["kind"] == "enter")
            .map(|e| (&e["tool"], &e["route"], &e["parent"]))
            .collect::<Vec<_>>();
        assert_eq!(
            json!(calls),
            json!([
                ["bash", "core", null],
                ["false", "core", 0],
                ["bash", "core", 0],
                ["echo", "core", 2],
                ["tr", "data", 2],
                ["true", "core", 0]
            ])
        );
        assert_eq!(events[2]["status"], 1);
        assert_eq!(events[8]["id"], 2);
        assert!(!detail.to_string().contains("private-value"));
        let missing = capture("no_such_command || true");
        assert_eq!(missing["events"][1]["implemented"], false);
        assert_eq!(missing["events"][2]["status"], 127);
        assert!(!missing.to_string().contains("no_such_command"));
        let full = capture(&"true;".repeat(MAX_CALLS + 1));
        assert_eq!(full["complete"], false);
        assert!(full["events"].as_array().unwrap().len() <= MAX_CALLS * 2);
    }
}

#[cfg(all(test, feature = "observation"))]
mod observation_tests {
    extern crate std;
    use super::*;
    use alloc::sync::Arc;

    #[derive(Default)]
    struct Records(std::sync::Mutex<Vec<Value>>);
    impl Recorder for Records {
        fn language_frame(&self, call: usize, pid: u32, raw: &[u8]) -> bool {
            self.record(
                call,
                "language",
                json!({"pid":pid, "frame":core::str::from_utf8(raw).unwrap()}),
            );
            true
        }
        fn record(&self, call: usize, kind: &'static str, data: Value) {
            self.0
                .lock()
                .unwrap()
                .push(json!({"call":call,"kind":kind,"data":data}));
        }
        fn finish(&self) -> Value {
            json!({"complete":true,"events":*self.0.lock().unwrap()})
        }
    }
    fn capture(s: &str, grouped: bool) -> (Output, Value) {
        let mut fs = Memory {
            log: Some(DispatchLog::new(s).observe(Arc::new(Records::default()))),
            ..Default::default()
        };
        fs.caps.pid = core::num::NonZeroU32::new(31);
        fs.dirs.insert("/".into(), 0o755);
        fs.write("/blocked", b"echo no", 0o644).unwrap();
        let mut session = Session::new("/").unwrap();
        session.set_bash_name();
        let parsed = if grouped {
            Script::bash_group(session, s)
        } else {
            Script::new(session, s)
        }
        .unwrap();
        let Step::Done(_, out) = parsed.advance(&mut fs) else {
            panic!()
        };
        let report = fs.log.take().unwrap().close(out.status);
        assert_eq!(report["observation"]["complete"], true);
        (out, report)
    }
    #[test]
    fn interpreter_frames_belong_only_to_the_executed_call() {
        let (out, report) = capture(
            "false && python3 -c 'print(0)'; python3 -c 'print(7)'",
            true,
        );
        assert_eq!(out.status, 0);
        assert_eq!(out.stdout, b"7\n");
        let calls = report["events"].as_array().unwrap();
        let python = calls.iter().find(|e| e["tool"] == "python3").unwrap();
        let mut bytes = Vec::new();
        let mut count = 0;
        let mut sealed = false;
        for item in report["observation"]["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["kind"] == "language")
        {
            assert!(!sealed);
            assert_eq!(item["call"], python["id"]);
            assert_eq!(item["data"]["pid"], 31);
            let raw = item["data"]["frame"].as_str().unwrap().as_bytes();
            assert_eq!(raw.last(), Some(&b'\n'));
            let row: Value = serde_json::from_slice(raw).unwrap();
            if row[0] == "seal" {
                assert_eq!(
                    row,
                    json!([
                        "seal",
                        count,
                        bytes.len(),
                        Observation::digest(&bytes),
                        null
                    ])
                );
                sealed = true;
            } else {
                if count == 0 {
                    assert_eq!(row[3], "begin");
                    assert_eq!(row[4][1], 31);
                }
                count += 1;
                bytes.extend_from_slice(raw);
            }
        }
        assert!(sealed && count > 0);
    }

    #[test]
    fn virtual_group_and_plain_keep_command_bytes_and_real_positions() {
        for (prefix, raw) in [
            ("", 1),
            ("\n", 2),
            ("echo 'é'\n# note\n", 3),
            ("cat <<'Q'\na\nQ\n", 4),
            ("echo x && ", 1),
        ] {
            for (cmd, code) in [("missing_command", 127), ("/blocked", 126)] {
                let s = format!("{prefix}{cmd}");
                let mut first = None;
                for (grouped, base) in [(false, 1), (true, 2)] {
                    let (out, r) = capture(&s, grouped);
                    assert_eq!(out.status, code);
                    assert_eq!(r["command_sha256"], Observation::digest(s.as_bytes()));
                    let items = r["observation"]["events"].as_array().unwrap();
                    let src = &items[0]["data"];
                    assert_eq!(
                        src["entry"],
                        if grouped {
                            "Script::bash_group"
                        } else {
                            "Script::new"
                        }
                    );
                    assert_eq!(src["sha256"], r["command_sha256"]);
                    assert_eq!(src["first_line"], base);
                    let diagnostic = items.iter().find(|e| e["kind"] == "diagnostic").unwrap();
                    let pos = &diagnostic["data"]["position"];
                    assert_eq!(pos["byte"], prefix.len());
                    assert_eq!(pos["raw_line"], raw);
                    assert_eq!(pos["line"], raw + base - 1);
                    assert_eq!(
                        diagnostic["data"]["stderr_sha256"],
                        Observation::digest(&out.stderr)
                    );
                    assert!(
                        r["events"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|e| e["kind"] == "return"
                                && e["id"] == diagnostic["call"]
                                && e["status"] == code)
                    );
                    if let Some(events) = first {
                        assert_eq!(events, r["events"]);
                    }
                    first = Some(r["events"].clone());
                }
            }
        }
    }
    #[test]
    fn nested_lookup_and_recovery_do_not_rewrite_outer_position() {
        let (out, r) = capture("bash -c 'missing_inner'; echo $?\n/blocked; echo $?", true);
        assert_eq!(out.status, 0);
        assert_eq!(out.stdout, b"127\n126\n");
        let rows = r["observation"]["events"].as_array().unwrap();
        let lines: Vec<_> = rows
            .iter()
            .filter(|e| e["kind"] == "diagnostic")
            .map(|e| e["data"]["position"]["line"].as_u64().unwrap())
            .collect();
        assert_eq!(lines, [1, 3]);
        assert_eq!(rows.iter().filter(|e| e["kind"] == "parse").count(), 2);
        let (out, r) = capture("true || missing_skipped", true);
        assert_eq!(out.status, 0);
        assert!(
            r["observation"]["events"]
                .as_array()
                .unwrap()
                .iter()
                .all(|e| e["kind"] != "diagnostic")
        );
    }
}
