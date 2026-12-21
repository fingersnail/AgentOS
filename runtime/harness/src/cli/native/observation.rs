//! Private, untimed diagnostics. This recorder exists only in an observation
//! build with a trusted dispatch consumer. Never return these paths to a tool.
use super::*;
use wagent_native_core::{DispatchLog, Observation, Recorder};

const MAX_EVENTS: usize = 1024;
const MAX_ENCODED: usize = 128 * 1024;
// Share a single recording budget across all interpreter calls in this
// job. Leave room for the producer's closing line at the payload limit.
const MAX_LANGUAGE: usize = 8 * 1024 * 1024 + 1024;

struct Stream {
    call: usize,
    pid: u32,
    jsonl: String,
}

#[derive(Default)]
struct Buffer {
    records: Vec<Json>,
    count: usize,
    bytes: usize,
    truncated: bool,
    language: Vec<Stream>,
    language_bytes: usize,
}

struct Trace(ThreadLock<Buffer>);

pub(super) fn attach(log: DispatchLog) -> DispatchLog {
    log.observe(Arc::new(Trace(ThreadLock::new(Buffer::default()))))
}

impl Recorder for Trace {
    fn record(&self, call: usize, kind: &'static str, data: Json) {
        self.0.with(|b| {
            let seq = b.count;
            b.count = b.count.saturating_add(1);
            if b.truncated || seq >= MAX_EVENTS || kind == "gap" {
                b.truncated = true;
                return;
            }
            let mut record = json!({"seq":seq,"call":call,"kind":kind,"data":data});
            if b.language_bytes != 0 {
                record["language_bytes"] = b.language_bytes.into();
            }
            b.bytes = b.bytes.saturating_add(record.to_string().len() + 1);
            if b.bytes > MAX_ENCODED {
                b.truncated = true;
                return;
            }
            b.records.push(record);
        });
    }
    fn language_frame(&self, call: usize, pid: u32, raw: &[u8]) -> bool {
        self.0.with(|b| {
            let Ok(line) = core::str::from_utf8(raw) else {
                b.truncated = true;
                return false;
            };
            if b.truncated
                || pid == 0
                || raw.len() > MAX_LANGUAGE - b.language_bytes
                || !line.ends_with('\n')
            {
                b.truncated = true;
                return false;
            }
            // One stream per actual call. Consecutive interpreter calls
            // can share a worker PID, never a call ID or seal.
            if b.language.last().is_none_or(|s| s.call != call) {
                b.language.push(Stream {
                    call,
                    pid,
                    jsonl: String::new(),
                });
            }
            let stream = b.language.last_mut().unwrap();
            if stream.pid != pid || stream.jsonl.try_reserve(line.len()).is_err() {
                b.truncated = true;
                return false;
            }
            stream.jsonl.push_str(line);
            b.language_bytes += raw.len();
            true
        })
    }
    fn finish(&self) -> Json {
        let b = self.0.with(core::mem::take);
        let root_parsed = b
            .records
            .iter()
            .any(|v| v["call"] == 0 && v["kind"] == "parse");
        let mut result = json!({"v":1,"complete":!b.truncated && root_parsed, "truncated":b.truncated,
            "count":b.count, "scope":"native-workspace",
            "identity":{"class":"owner","name":Stat::OWNER,"group":Stat::OWNER}});
        result["events"] = Json::Array(b.records);
        if !b.language.is_empty() {
            result["language"] = Json::Array(
                b.language
                    .into_iter()
                    .map(|stream| {
                        let mut item = json!({"call":stream.call,"pid":stream.pid});
                        item["jsonl"] = Json::String(stream.jsonl);
                        item
                    })
                    .collect(),
            );
        }
        result
    }
}

pub(super) fn backing(region: &Region) -> Json {
    json!({"object":Observation::digest(region.object.to_string().as_bytes()),
        "offset":region.offset,"capacity":region.length})
}

impl View<'_> {
    pub(super) fn opened(&self, path: &str, op: Json, outcome: &CmdResult<FileResult>) {
        if let Some(log) = self.observation() {
            let (status, file) = match outcome {
                Ok(FileResult::Read(slice)) => {
                    let mut file = backing(&slice.region);
                    file["version"] = slice.source.revision().version.into();
                    file["size"] = slice.length.into();
                    (0, file)
                }
                Ok(FileResult::Completed { code, .. }) => (*code, Json::Null),
                Ok(FileResult::Missing { .. }) => (2, Json::Null),
                Err(_) => (1, Json::Null),
            };
            log.record(
                "file",
                json!({"path":path,"operation":op,"status":status,
                "file":file,"error":outcome.as_ref().err()}),
            );
        }
    }
}

// These helpers record the actual result, including failed reads on a
// previously granted handle. They never reopen the path to gather evidence.
pub(super) fn read(
    log: Option<&Observation>,
    path: &str,
    offset: u64,
    bytes: &[u8],
    r: &CmdResult<()>,
) {
    if let Some(log) = log {
        log.record(
            "read",
            json!({"path":path,"offset":offset,"bytes":bytes.len(),
            "status":u8::from(r.is_err()),"error":r.as_ref().err(),
            "sha256":r.as_ref().ok().map(|_| Observation::digest(bytes))}),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn language_bytes_retain_order_and_loss_cannot_look_complete() {
        let trace = Trace(ThreadLock::new(Buffer::default()));
        trace.record(0, "parse", Json::Null);
        assert!(trace.language_frame(1, 7, b"[1]\n"));
        trace.record(1, "stage", Json::Null);
        assert!(trace.language_frame(1, 7, b"[2]\n"));
        assert!(trace.language_frame(2, 7, b"[3]\n"));
        let o = trace.finish();
        assert_eq!(o["events"][1]["language_bytes"], 4);
        assert_eq!(o["language"][0]["jsonl"], "[1]\n[2]\n");
        assert_eq!(o["language"][1]["call"], 2);
        trace.record(0, "parse", Json::Null);
        trace.0.with(|b| b.language_bytes = MAX_LANGUAGE - 4);
        assert!(trace.language_frame(1, 7, b"[4]\n"));
        assert!(!trace.language_frame(1, 7, b"[5]\n"));
        assert_eq!(trace.finish()["complete"], false);
        assert!(!trace.language_frame(1, 0, b"[1]\n"));
        assert_eq!(trace.finish()["truncated"], true);
    }
    #[test]
    fn closed_call_and_overflow_are_not_silent() {
        let log = attach(DispatchLog::new("true"));
        let handle = log.observation().unwrap();
        for _ in 0..=MAX_EVENTS {
            handle.record("event", Json::Null);
        }
        drop(handle);
        let report = log.close(0);
        assert_eq!(report["complete"], true);
        let d = &report["observation"];
        assert_eq!(d["count"], MAX_EVENTS + 1);
        assert_eq!(d["truncated"], true);
        assert_eq!(d["events"].as_array().unwrap().len(), MAX_EVENTS);
        assert_eq!(d["complete"], false);
        let log = attach(DispatchLog::new("true"));
        let handle = log.observation().unwrap();
        handle.record("parse", Json::Null);
        assert_eq!(log.close(0)["observation"]["complete"], false);
        drop(handle);
    }
}
