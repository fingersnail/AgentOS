use agent_assembly::Registry;
use alloc::{format, sync::Arc};
use core::hint::black_box;
use probe_trace_stream::{BenchTrace, TraceSample};
use iface_platform::{BootConfig, Clock, MechanismSwitches};
use iface_serial::SerialDevice;
use serde_json::{Value, json};

fn accumulate(n: u64, mut observe: impl FnMut(u64)) -> u64 {
    let mut sum = 0;
    for i in 0..n {
        sum += black_box(i);
        observe(i);
    }
    black_box(sum)
}

pub(super) fn run(r: &Registry) {
    let config = r.require::<Arc<dyn BootConfig>>();
    let clock = r.require::<Arc<dyn Clock>>();
    let trace = r.require::<Arc<dyn BenchTrace>>();
    let serial = r.require::<Arc<dyn SerialDevice>>();
    let params: Value = serde_json::from_str(
        config
            .get("BENCH_PARAMS")
            .unwrap_or(r#"{"iterations":1000}"#),
    )
    .expect("invalid BENCH_PARAMS");
    let n = params["iterations"]
        .as_u64()
        .expect("expected positive iterations");
    assert!(
        n > 0 && u128::from(n) * u128::from(n - 1) / 2 <= u128::from(u64::MAX),
        "iteration sum out of range"
    );
    let seed: u64 = config
        .get("BENCH_SEED")
        .unwrap_or("17")
        .parse()
        .expect("invalid BENCH_SEED");
    let case = config.get("BENCH_CASE").unwrap_or("overhead");
    let mechanisms = r.require::<Arc<dyn MechanismSwitches>>();
    let switches = mechanisms
        .overrides()
        .expect("registered mechanism overrides");
    let variant = config.get("BENCH_VARIANT").unwrap_or("full");

    let cpu = agent_base::smp::current();
    trace
        .reserve_samples(cpu, n.try_into().expect("ring size"))
        .expect("provision measurement ring");
    let start = clock.now_ns();
    let off_checksum = accumulate(n, |_| {});
    let off_ns = clock.now_ns() - start;
    let start = clock.now_ns();
    accumulate(n, |_| {
        black_box(clock.now_ns());
    });
    let clock_loop_ns = clock.now_ns() - start;
    let mut emitted = 0u64;
    let start = clock.now_ns();
    let on_checksum = accumulate(n, |i| {
        let sample = TraceSample {
            time_ns: clock.now_ns(),
            kind: "iteration",
            object: None,
            activity: None,
            value: i,
        };
        if trace.record_sample(cpu, sample).is_ok() {
            emitted += 1;
        }
    });
    let on_ns = clock.now_ns() - start;
    trace.drain_samples(cpu);
    let _ = trace.record(&json!({
        "kind":"overhead", "time_ns":clock.now_ns(), "off_checksum":off_checksum,
        "on_checksum":on_checksum, "off_ns":off_ns, "on_ns":on_ns, "emitted":emitted,
        "clock_loop_ns":clock_loop_ns, "clock_reads":n
    }));
    let stats = trace.finish();
    let end = json!({"case":case, "params":params, "seed":seed, "variant":variant, "switches":switches,
                     "channel":stats.channel, "count":stats.count, "lost":stats.lost});
    serial
        .write(format!("bench-overhead clock reads={n} elapsed_ns={clock_loop_ns} empty_ns={off_ns}\nm5 end {end}\nbench-overhead: ok\n").as_bytes())
        .expect("benchmark console");
}
