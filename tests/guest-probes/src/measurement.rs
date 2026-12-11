use agent_assembly::Registry;
use alloc::sync::Arc;
use iface_measure::Measurements;
use iface_serial::SerialDevice;

mod dispatch;
mod model_profile;
mod overhead;
mod wake;

pub(super) fn install(r: &mut Registry) {
    r.scenario("bench-overhead", overhead::run);
    r.scenario("bench-wake", wake::run);
    r.scenario("bench-activity-dispatch", dispatch::run);
    r.scenario("bench-stream-latency", model_profile::run);
    r.scenario("measure-echo", |r| {
        let measure = r.require::<Arc<dyn Measurements>>();
        measure.enable(true);
        r.run("echo");
        measure.enable(false);
        let serial = r.require::<Arc<dyn SerialDevice>>().as_ref();
        agent_measure::export(measure.as_ref(), serial, agent_base::smp::count()).expect("measurement export");
        serial.write(b"measure-echo: ok\n").unwrap();
    });
}
