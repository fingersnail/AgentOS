use super::*;
use alloc::string::ToString;
use iface_activity::{EndState, State, WaitCondition};

impl Work<'_> {
    pub(super) fn wait_chain(&self, group: usize, agent: usize, start: &Start) -> usize {
        let _claims = scenarios::ManualClaims::new(self.r);
        let acts = self.r.require::<Arc<dyn Activities>>();
        let length = self.cfg.params["chain"].as_u64().unwrap() as usize;
        assert!(length > 0);
        let create = || acts.create(start.clone()).unwrap();
        let mut chain: Vec<_> = (1..length).map(|_| create()).collect();
        let background: Vec<_> = (0..self.cfg.params["background"].as_u64().unwrap())
            .map(|_| create())
            .collect();
        chain.push(create());
        let leaf_ready = self.clock.now_ns();
        let mut edges = Vec::new();
        let mut dispatched = 0;
        for pair in chain.windows(2) {
            let task = acts.next(0).unwrap();
            dispatched += 1;
            assert_eq!(task.id, pair[0]);
            acts.wait(
                &task.id,
                task.resume,
                WaitCondition::Activity(pair[1].clone()),
            )
            .unwrap();
            let State::Waiting(WaitCondition::Activity(target)) = acts.get(&task.id).unwrap().state
            else {
                panic!("missing activity dependency")
            };
            edges.push((task.id, target));
        }
        let ready = acts.ready_queue();
        let competing: Vec<_> = ready
            .iter()
            .filter(|id| background.contains(id))
            .map(ToString::to_string)
            .collect();
        let mut order = Vec::new();
        let mut root_done = None;
        for _ in 0..chain.len() + background.len() {
            let task = acts.next(0).expect("chain or competing activity");
            dispatched += 1;
            acts.finish(&task.id, EndState::Completed(None)).unwrap();
            if chain.contains(&task.id) {
                order.push(task.id.to_string());
                if task.id == chain[0] {
                    root_done = Some(self.clock.now_ns());
                }
            }
        }
        let edges: Vec<_> = edges
            .iter()
            .map(|(a, b)| [a.to_string(), b.to_string()])
            .collect();
        self.record(json!({"kind":"wait-chain","group":group,"agent":agent,"blocked_on":edges,
            "completion_order":order,"runnable_background":competing,"leaf_ready_ns":leaf_ready,"root_done_ns":root_done.unwrap()}));
        dispatched
    }
}
