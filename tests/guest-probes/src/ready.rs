use agent_assembly::Registry;
use agent_base::machine::print;
use alloc::{format, string::String, sync::Arc, vec::Vec};
use iface_activity::{Activities, WaitCondition};
use iface_harness::{Continuation, Harness, HarnessHost, Input, Step};
use iface_kernel::Value;

struct Job(usize);

pub(super) use crate::claims::manual_claims;

impl Harness for Job {
    fn step(&self, _: Input) -> Result<Step, String> {
        print(format_args!(
            "fifo start {} {}\n",
            self.0,
            agent_base::smp::current()
        ));
        Ok(agent_services::system::step(Continuation::Finished))
    }
}

pub fn run(r: &Registry) {
    let d = r.require::<Arc<dyn Activities>>();
    let previous = manual_claims(d.as_ref(), true);
    let host = r.require::<Arc<dyn HarnessHost>>();
    let mut ids = Vec::new();
    for i in 0..8 {
        let agent =
            agent_services::system::mount(r, &format!("test.fifo.{i}"), Arc::new(Job(i))).unwrap();
        host.send(&agent, &agent, None, Value::U64(i as u64))
            .unwrap();
        host.wake_one().unwrap().expect("delivered activation");
        let a = d.next(0).unwrap();
        assert_eq!(a.start.agent, agent);
        let id = a.id;
        d.wait(&id, a.resume, WaitCondition::InterfaceReply(id.clone()))
            .unwrap();
        ids.push(id);
    }
    for i in [5, 1, 7, 2, 4, 0, 6, 3] {
        assert_eq!(
            d.signal(&WaitCondition::InterfaceReply(ids[i].clone())),
            [ids[i].clone()]
        );
        print(format_args!("fifo ready {i}\n"));
    }
    for _ in &ids {
        let a = d.next(0).unwrap();
        d.execute(&a).unwrap();
    }
    manual_claims(d.as_ref(), previous);
    print(format_args!("test-ready-fifo: ok\n"));
}
