use super::*;
use core::cell::Cell;
use probe_trace_stream::BenchTrace;
use iface_model::{ModelCounters, ModelIo};
use iface_object::SwapStore;
use iface_platform::{BootConfig, MechanismSwitches, MemoryAccounting};

mod arithmetic;
mod environment;
mod model;

struct Bench {
    _claims: ManualClaims,
    s: Scene,
    trace: Arc<dyn BenchTrace>,
    config: Arc<dyn BootConfig>,
    params: Json,
    seed: u64,
    switches: Arc<dyn MechanismSwitches>,
    memory: Arc<dyn MemoryAccounting>,
    swap: Option<Arc<dyn SwapStore>>,
    io: Arc<dyn ModelIo>,
    initial_model: ModelCounters,
    initial_stream: (u64, u64, u64),
    copied: Cell<u64>,
    dispatches: Cell<u64>,
}

fn variant(config: &dyn BootConfig) -> Option<&str> {
    config.get("BENCH_VARIANT")
}

impl Bench {
    fn new(name: &'static str, r: &Registry) -> Self {
        let config = service::<dyn BootConfig>(r);
        let (s, claims) = Scene::manual(name, r);
        let io = service::<dyn ModelIo>(r);
        Self {
            _claims: claims,
            initial_stream: s.stream.execution_counts(),
            initial_model: io.counters(),
            s,
            io,
            switches: service(r),
            memory: service(r),
            swap: r.get::<Arc<dyn SwapStore>>().cloned(),
            copied: Cell::new(0),
            dispatches: Cell::new(0),
            trace: service(r),
            params: serde_json::from_str(config.get("BENCH_PARAMS").unwrap()).unwrap(),
            seed: config.get("BENCH_SEED").unwrap().parse().unwrap(),
            config,
        }
    }
    fn param(&self, name: &str) -> u64 {
        self.params[name]
            .as_u64()
            .expect("unsigned benchmark parameter")
    }
    fn record(&self, row: Json) {
        self.trace.record(&row).expect("benchmark trace");
    }
    // Explicit payload copies into the workload's owned buffers. Frame
    // dispatch and observational serialization are accounted for separately.
    fn copied(&self, bytes: usize) {
        self.copied.set(self.copied.get() + bytes as u64);
    }
    fn word_object(&self, value: u64) -> ObjectId {
        let bytes = value.to_le_bytes();
        let object = self
            .s
            .objects
            .create(
                "environment-region",
                ObjectData {
                    bytes: bytes.to_vec(),
                    references: vec![],
                },
            )
            .unwrap();
        self.copied(bytes.len());
        object.id
    }
    fn word_region(&self, env: &ObjectId, name: &str, value: u64) -> ObjectId {
        let id = self.word_object(value);
        self.s.bind_region(env, name, &id, 8);
        id
    }
    fn phases(&self, cursor: &mut usize) {
        if iface_environment::timing::ENABLED {
            let spans = iface_environment::timing::drain(cursor);
            self.record(json!({"kind":"phase-trace","spans":spans}));
        }
    }
    fn mechanisms(&self) -> bool {
        let effective = self.switches.effective().expect("effective mechanisms");
        if self.config.get("BENCH_ABLATION") == Some("1") {
            for key in [
                iface_platform::parameters::SUBSCRIPTION_INDEX,
                iface_platform::parameters::EVENT_COALESCE,
                iface_platform::parameters::SWAP,
                iface_platform::parameters::WAIT_SCHED,
                iface_platform::parameters::CONTEXT_SHARING,
                iface_platform::parameters::MODEL_IO,
                iface_platform::parameters::NATIVE_STREAM,
            ] {
                if !effective.contains_key(key) {
                    self.s.line(&format!("m5 unsupported {key} registration"));
                    return false;
                }
            }
        }
        let swap_bytes = self.swap.as_ref().map_or(0, |swap| swap.used_bytes());
        let (native, interpreted, ns) = self.s.stream.execution_counts();
        let (n0, i0, t0) = self.initial_stream;
        let model = self.io.counters();
        let old = self.initial_model;
        self.record(json!({"kind":"mechanisms","effective":effective,"costs":{
            "native_steps":native-n0,"interpreted_steps":interpreted-i0,"translation_ns":ns-t0,
            "dispatches":self.dispatches.get(),"copied_bytes":self.copied.get(),
            "ram_bytes":self.memory.snapshot().used_bytes,"swap_bytes":swap_bytes,
            "connections":model.connections-old.connections,"tls_handshakes":model.tls_handshakes-old.tls_handshakes,
            "prefix_cache_hits":model.prefix_cache_hits-old.prefix_cache_hits,
            "model_io_requests":model.model_io_requests-old.model_io_requests,"direct_requests":model.direct_requests-old.direct_requests
        }}));
        true
    }
    fn finish(&self, result: u64) {
        self.outcome(
            json!({"kind":"outcome","result":result,"reply":"","input_tokens":0,"output_tokens":0}),
        );
    }
    fn outcome(&self, row: Json) {
        if !self.mechanisms() {
            return;
        }
        self.record(row);
        let summary = self.trace.finish();
        if self.config.get("BENCH_TRACE") == Some("disk") && summary.channel != "disk" {
            self.s.line("m5 unsupported scratch-disk");
            return;
        }
        self.s.line(&format!("m5 end {}", json!({
            "case":self.config.get("BENCH_CASE"), "params":self.params, "seed":self.seed,
            "variant":variant(self.config.as_ref()).unwrap_or("full"), "switches":self.switches.overrides().unwrap(), "channel":summary.channel,
            "count":summary.count, "lost":summary.lost
        })));
        self.s.line(&format!("{}: ok", self.s.name));
    }
}

pub(crate) fn q3(r: &Registry) {
    let config = service::<dyn BootConfig>(r);
    match config.get("BENCH_CASE") {
        Some("q3-model") if matches!(variant(config.as_ref()), Some("full" | "no-model")) => {
            model::run(&Bench::new("bench-q3", r));
        }
        Some("q3-stream") if matches!(variant(config.as_ref()), Some("full" | "no-native")) => {
            let b = Bench::new("bench-q3", r);
            b.finish(arithmetic::run(&b));
        }
        _ => service::<dyn SerialDevice>(r)
            .write(b"m5 unsupported BENCH_CASE or BENCH_VARIANT\n")
            .unwrap(),
    }
}

pub(crate) fn q4(r: &Registry) {
    let b = Bench::new("bench-q4", r);
    let result = match (b.config.get("BENCH_CASE"), variant(b.config.as_ref())) {
        (Some("q4-mechanisms"), Some("full")) => environment::mechanisms(&b, r),
        (Some("q4-operations"), Some("full" | "no-native")) => environment::operations(&b),
        (Some("q4-missing"), Some("full" | "no-native" | "no-wait")) => {
            let repetitions = b.params["repetitions"].as_u64().unwrap_or(1);
            assert!(repetitions > 0, "empty recovery sample");
            (0..repetitions).map(|_| environment::recovery(&b)).last().unwrap()
        },
        _ => {
            b.s.line("m5 unsupported BENCH_CASE or BENCH_VARIANT");
            return;
        }
    };
    b.finish(result);
}

fn boundary(s: &Scene, activity: &ObjectId, expected: ContentHash) -> iface_stream::Boundary {
    loop {
        match s.scheduled(activity, Service::step) {
            Progress::Continue => {}
            Progress::Boundary(e) => {
                assert_eq!(e, edge(expected));
                return s.stream.boundary(activity).unwrap();
            }
            other => panic!("expected fragment boundary, got {other:?}"),
        }
    }
}

fn append(s: &Scene, flow: &ObjectId, from: ContentHash, target: ContentHash) {
    s.stream
        .edit(
            flow,
            Edit::Append {
                edge: edge(from),
                fragment: target,
            },
        )
        .unwrap();
}

fn samples(s: &Scene) -> Vec<Record> {
    let batch = s.measurements.drain((s.cpu)(), 2048);
    assert_eq!(
        batch.lost, 0,
        "benchmark phase exceeded its measurement ring"
    );
    batch.records
}
