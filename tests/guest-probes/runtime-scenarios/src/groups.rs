//! Serial projection consumed by the object group recording reader.
use super::*;
use alloc::string::ToString;
use iface_object::ChangeGroupObserver;
use serde_json::json;

struct GroupStream {
    serial: Arc<dyn SerialDevice>,
    writer: ThreadLock<()>,
}

pub(super) fn install(r: &mut Registry) {
    let enabled = r.require::<Arc<dyn iface_platform::MechanismSwitches>>()
        .register("agentos.trace.object_groups", false)
        .expect("register object group tracing");
    if enabled {
        r.provide::<Arc<dyn ChangeGroupObserver>>(Arc::new(GroupStream {
            serial: r.require::<Arc<dyn SerialDevice>>().clone(),
            writer: ThreadLock::new(()),
        }));
    }
}

impl GroupStream {
    fn row(&self, value: serde_json::Value) {
        if let Ok(json) = serde_json::to_vec(&value) {
            let mut line = Vec::with_capacity(11 + json.len());
            line.extend_from_slice(b"d53 group ");
            line.extend_from_slice(&json);
            line.push(b'\n');
            self.writer.with(|_| {
                if self.serial.write(&line).is_err() {
                    let _ = self.serial.write(b"d53 group {\"kind\":\"lost\"}\n");
                }
            });
        }
    }
}

impl ChangeGroupObserver for GroupStream {
    fn group(&self, id: u64, start_ns: u64, end_ns: u64, start_cpu: u32, end_cpu: u32) {
        self.row(json!({"kind":"group","group":id,"start_ns":start_ns,"end_ns":end_ns,
                        "start_cpu":start_cpu,"end_cpu":end_cpu}));
    }
    fn published(&self, group: u64, order: usize, object: &ObjectId, at_ns: u64) {
        self.row(json!({"kind":"event","group":group,"order":order,
                        "object":object.to_string(),"published_ns":at_ns}));
    }
    fn finished(&self, group: u64, objects: &[ObjectId]) {
        let ids: Vec<_> = objects.iter().map(ToString::to_string).collect();
        self.row(json!({"kind":"return","op":"end_group","result":"Ok","group":group,
                        "deferred":false,"changed_objects":ids}));
    }
}
