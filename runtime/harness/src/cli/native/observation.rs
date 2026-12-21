//! Private, untimed diagnostics. This recorder exists only in an observation
//! build with a trusted dispatch consumer. Never return these paths to a tool.
use super::*;
use wagent_native_core::{DispatchLog, Observation, Recorder};

const MAX_EVENTS: usize = 1024;
const MAX_ENCODED: usize = 128 * 1024;

#[derive(Default)]
struct Buffer {
    records: Vec<Json>,
    count: usize,
    bytes: usize,
    truncated: bool,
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
            let record = json!({"seq":seq,"call":call,"kind":kind,"data":data});
            b.bytes = b.bytes.saturating_add(record.to_string().len() + 1);
            if b.bytes > MAX_ENCODED {
                b.truncated = true;
                return;
            }
            b.records.push(record);
        });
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
