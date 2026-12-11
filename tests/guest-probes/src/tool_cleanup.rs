//! Inspect the two jobs returned by this test's worker after its gateway reply, on the same boot.
use agent_assembly::Registry;
use agent_base::machine::print;
use alloc::sync::Arc;
use iface_activity::{Activities, ActivityError, EndState, State};
use iface_object::ObjectId;
use iface_platform::Clock;
use iface_serial::SerialDevice;

fn read_job(serial: &dyn SerialDevice) -> ObjectId {
    let mut line = [0; 41]; // "activity_" and a 32-digit hexadecimal ID
    let mut len = 0;
    loop {
        match serial.try_read().expect("q046 serial input") {
            Some(b'\n' | b'\r') if len == 0 => continue,
            Some(b'\n' | b'\r') => break,
            Some(byte) => {
                assert!(len < line.len(), "invalid q046 activity ID");
                line[len] = byte;
                len += 1;
            }
            None => agent_base::carriers::yield_now(),
        }
    }
    let id = ObjectId::parse(core::str::from_utf8(&line[..len]).unwrap()).expect("q046 activity ID");
    assert_eq!(id.kind, "activity");
    id
}

pub fn run(r: &Registry) {
    let clock = r.require::<Arc<dyn Clock>>();
    let since = clock.now_ns();
    r.run("m4-demo");
    // Inspect the activities as soon as the gateway finishes its dispatch loop.
    let serial = r.require::<Arc<dyn SerialDevice>>();
    let activities = r.require::<Arc<dyn Activities>>();
    for _ in 0..2 {
        let id = read_job(serial.as_ref());
        let state = match activities.get_shared(&id) {
            Ok(a) => match &a.state {
                State::Created => "created",
                State::Ready => "ready",
                State::Running { .. } => "running",
                State::Waiting(_) => "waiting",
                State::Ended(EndState::Cancelled) => "cancelled",
                State::Ended(EndState::Completed(_)) => "completed",
                State::Ended(EndState::Failed(_)) => "failed",
            },
            Err(ActivityError::Unknown) => "absent",
            Err(error) => panic!("q046 activity lookup: {error:?}"),
        };
        let elapsed_ms = (clock.now_ns() - since) / 1_000_000;
        print(format_args!("q046 activity {id} {state} {elapsed_ms}\n"));
    }
    print(format_args!("q046 cleanup inspected\n"));
}
