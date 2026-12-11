extern crate std;
use super::*;
use agent_assembly::RunUntilIdle;
use agent_runtime::Runtime;
use alloc::string::String;
use core::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use iface_platform::{Carriers, Entropy, PlatformError};
use iface_serial::SerialError;
use std::sync::Mutex;
#[path = "../../../../runtime/install/test_support/ram.rs"]
pub(crate) mod ram;

#[derive(Default)]
struct Host {
    now: AtomicU64,
    serial: Mutex<Vec<u8>>,
    window_ack: AtomicU8,
}

impl Clock for Host {
    fn now_ns(&self) -> u64 {
        self.now.fetch_add(1, Ordering::Relaxed)
    }
}

impl Entropy for Host {
    fn fill(&self, dst: &mut [u8]) -> Result<(), PlatformError> {
        dst.copy_from_slice(&u128::from(self.now_ns()).to_le_bytes());
        Ok(())
    }
}

impl SerialDevice for Host {
    fn write(&self, bytes: &[u8]) -> Result<(), SerialError> {
        self.serial.lock().unwrap().extend_from_slice(bytes);
        match bytes {
            b"q2-window begin\n" => self.window_ack.store(b'B', Ordering::Release),
            b"q2-window end\n" => self.window_ack.store(b'E', Ordering::Release),
            _ => {}
        }
        Ok(())
    }

    fn try_read(&self) -> Result<Option<u8>, SerialError> {
        let ack = self.window_ack.swap(0, Ordering::AcqRel);
        Ok((ack != 0).then_some(ack))
    }
}

impl Carriers for Host {
    fn dispatch(&self, cpu: CpuId, step: Box<dyn FnOnce() + Send>) -> Result<(), PlatformError> {
        if cpu != 0 {
            return Err(PlatformError::InvalidCpu);
        }
        step();
        Ok(())
    }
}


fn boot(host: &Arc<Host>, disk: Option<Arc<dyn BlockDevice>>) -> Registry {
    let mut r = Registry::default();
    r.provide::<Arc<dyn Clock>>(host.clone());
    r.provide::<Arc<dyn Entropy>>(host.clone());
    r.provide::<Arc<dyn Carriers>>(host.clone());
    r.provide::<Arc<dyn SerialDevice>>(host.clone());
    r.provide(RunUntilIdle(|| {}));
    if let Some(device) = disk { r.provide(device); }
    agent_services::install(&mut r);
    install(&mut r);
    r
}

fn test_swap_device() -> Arc<dyn BlockDevice> {
    Arc::new(ram::Ram(ThreadLock::new(Vec::new())))
}

#[test]
fn waiting_agent_can_be_evicted_and_a_conflict_does_not_hold_other_recipients() {
    let host = Arc::new(Host::default());
    let installed = boot(&host, Some(test_swap_device()));
    bind_environments(&installed).unwrap();

    // Give the guest only the contracts an alternate provider needs to implement.
    let mut r = Registry::default();
    r.provide(installed.require::<iface_system_agent::SystemServices>().clone());
    r.provide(Arc::clone(installed.require::<Arc<dyn iface_harness::HarnessHost>>()));
    r.provide(Arc::clone(installed.require::<Arc<dyn iface_object::AgentWorkingSet>>()));
    r.provide(Arc::clone(installed.require::<Arc<dyn AgentPaging>>()));
    r.provide(Arc::clone(installed.require::<Arc<dyn Activities>>()));
    r.provide(Arc::clone(installed.require::<Arc<dyn Contexts>>()));
    r.provide(Arc::clone(installed.require::<Arc<dyn SerialDevice>>()));
    review::waiting_image(&r);
}

#[test]
fn deleting_the_default_subscription_through_a_harness_removes_its_route() {
    let host = Arc::new(Host::default());
    let r = boot(&host, Some(test_swap_device()));
    bind_environments(&r).unwrap();
    review::subscriptions::lifecycle(&r);
}

#[test]
fn installed_echo_runs_through_shared_services() {
    let host = Arc::new(Host::default());
    let r = boot(&host, None);
    r.run("echo");
    assert_eq!(
        String::from_utf8(host.serial.lock().unwrap().clone()).unwrap(),
        "echo from A\nsmoke: ok\n"
    );
    assert_eq!(
        r.require::<Arc<dyn Objects>>().list("agent").unwrap().len(),
        2
    );
    let runtime = Arc::downgrade(r.require::<Arc<Runtime>>());
    let env = Arc::downgrade(&bind_environments(&r).unwrap());
    drop(r);
    assert!(runtime.upgrade().is_none() && env.upgrade().is_none());
}

fn coordination_rows(case: &'static str, params: &'static str) -> Vec<serde_json::Value> {
    use probe_trace_stream::{BenchTrace, TraceError, TraceSummary};
    use iface_platform::BootConfig;
    use serde_json::Value as Json;
    struct Settings(&'static str, &'static str);
    impl BootConfig for Settings {
        fn get(&self, name: &str) -> Option<&str> {
            match name {
                "BENCH_CASE" => Some(self.0),
                "BENCH_SEED" => Some("1"),
                "BENCH_VARIANT" => Some("full"),
                "BENCH_TRACE" => Some("serial"),
                "BENCH_PARAMS" => Some(self.1),
                "SCHEDULER_POLICY" if self.0 == "q2-subscription-order" => Some("dependency"),
                _ => None,
            }
        }
    }
    impl iface_platform::MemoryAccounting for Settings {
        fn snapshot(&self) -> iface_platform::MemoryUsage {
            iface_platform::MemoryUsage {
                kernel_image_bytes: 0,
                heap_allocated_bytes: 0,
                heap_reserved_bytes: 0,
                frame_bytes: 0,
                used_bytes: 0,
            }
        }
    }
    #[derive(Default)]
    struct Rows(Mutex<Vec<Json>>);
    impl BenchTrace for Rows {
        fn record(&self, row: &Json) -> Result<(), TraceError> {
            self.0.lock().unwrap().push(row.clone());
            Ok(())
        }
        fn drain_cpu(&self, _: &dyn iface_measure::Measurements, _: u32) {}
        fn finish(&self) -> TraceSummary {
            TraceSummary {
                channel: "serial",
                count: self.0.lock().unwrap().len() as u64,
                lost: 0,
            }
        }
    }
    let mut r = boot(&Arc::new(Host::default()), Some(test_swap_device()));
    r.provide::<Arc<dyn BootConfig>>(Arc::new(Settings(case, params)));
    r.provide::<Arc<dyn iface_platform::MemoryAccounting>>(Arc::new(Settings(case, params)));
    let trace = Arc::new(Rows::default());
    r.provide::<Arc<dyn BenchTrace>>(trace.clone());
    // The freestanding timer service mounts this receiver at boot. The host
    // fixture uses the same receiver on a synchronous carrier.
    let receiver = r.require::<Arc<Runtime>>().enable_wake_receiver(
        r.require::<Arc<dyn Carriers>>().clone(),
        1,
        || {},
        None,
        |failure| panic!("{failure:?}"),
    );
    receiver.enable_executor_dispatch();
    r.provide::<Arc<dyn iface_event::WakeMeasurements>>(receiver);
    let env = bind_environments(&r).unwrap();
    r.provide(env);
    r.run("bench-q2");
    core::mem::take(&mut *trace.0.lock().unwrap())
}

#[test]
fn congestion_dispatches_a_real_subscribed_hub() {
    let rows = coordination_rows(
        "q2-subscription-order",
        r#"{"agents":8,"subscriptions":2,"rate":1000000000,"fanout":2,"events":2,"burst":1,"hub_subscribers":2,"chain_depth":2,"ready_activities":6,"work_iterations":64}"#,
    );
    let receipt = rows
        .iter()
        .find(|r| r["kind"] == "subscription-order")
        .unwrap();
    assert_eq!(receipt["ready"], 6);
    assert_eq!(receipt["hub_subscribers"], 2);
    assert_eq!(receipt["chain_depth"], 2);
    assert!(receipt["hub_dispatch_ordinal"].as_u64().unwrap() < 6);
    assert!(receipt["hub_ready_to_claim_ns"].as_u64().unwrap() > 0);
    let waves: Vec<_> = rows.iter().filter(|r| r["kind"] == "subscription-order-wave").collect();
    assert_eq!(waves.len(), 4);
    for wave in waves {
        let producers = wave["producer_rank_changes"].as_u64().unwrap();
        let subscribers = wave["subscriber_rank_changes"].as_u64().unwrap();
        assert_eq!(wave["subscription_rank_changes"], producers + subscribers);
        if wave["load"] == "idle" {
            assert_eq!(producers, 0);
        } else {
            assert!(wave["subscription_rank_changes"].as_u64().unwrap() > 0);
            assert_eq!(wave["hub_dispatch_ordinal"], 0);
        }
        assert_eq!(wave["subscriber_wake_ns"].as_array().unwrap().len(), 2);
    }
}

#[test]
fn coordination_boot_wakes_only_the_registered_bucket_including_a_partial_bucket() {
    let rows = coordination_rows(
        "q2-context",
        r#"{"agents":5,"subscriptions":3,"rate":1000000000,"fanout":3,"events":3,"burst":1,"prefix_bytes":4096}"#,
    );
    let sleep = rows.iter().find(|r| r["kind"] == "sleep").unwrap();
    assert_eq!(sleep["sleeping"], 5);
    assert_eq!(sleep["registered"], 15);
    assert!(sleep["swap_before_bytes"].as_u64().is_some());
    assert!(sleep["swap_after_bytes"].as_u64().is_some());
    let reader = rows.iter().find(|r| r["kind"] == "context").unwrap();
    let mut digest = agent_base::sha256::Sha256::new();
    for ordinal in 0..5 {
        use agent_base::sha256::Digest;
        digest.update(agent_base::sha256::Sha256::digest(
            alloc::format!("{}/{ordinal}", "x".repeat(4096)).as_bytes(),
        ));
    }
    use agent_base::sha256::Digest;
    assert_eq!(
        reader["assembled_sha256"],
        iface_object::ContentHash(digest.finalize().into()).to_string()
    );
    assert_eq!(reader["copied_bytes"], 4096 + 5 * 2);
    let mut woke: Vec<_> = rows
        .iter()
        .filter(|r| r["kind"] == "wake")
        .map(|r| (r["group"].as_u64().unwrap(), r["agent"].as_u64().unwrap()))
        .collect();
    woke.sort_unstable();
    assert_eq!(
        woke,
        [(0, 3), (0, 4), (1, 0), (1, 1), (1, 2), (2, 3), (2, 4)]
    );
}

#[test]
fn pipeline_attributes_each_worker_claim_through_the_measurement_service() {
    let rows = coordination_rows("q2-window",
        r#"{"agents":3,"subscriptions":1,"rate":1000000000,"fanout":2,"events":2,"burst":1,"continuous":1,"pipeline":1,"window_profile":1}"#);
    let wakes: Vec<_> = rows.iter().filter(|row| row["kind"] == "wake").collect();
    assert_eq!(wakes.len(), 3);
    for wake in wakes {
        assert_eq!(wake["claim_cpu"], 0);
        assert!(wake["request_ns"].as_u64().unwrap() <= wake["claim_ns"].as_u64().unwrap());
    }
    let cpu = rows.iter().find(|row| row["kind"] == "window-cpu").unwrap();
    assert!(cpu["carrier_launches"].as_u64().unwrap() > 0);
}
