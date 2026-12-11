use super::*;
use compat::sampling::{Counts, Sampling, Workers};
use iface_environment::ForkMode;
use iface_platform::{Carriers, MemoryAccounting};

#[derive(serde::Deserialize)]
pub(super) struct Workload {
    count: usize,
    environments: usize,
    cpus: u32,
    commands: Vec<Vec<String>>,
}

impl Workload {
    pub(super) fn run(self, s: &Scene<'_>, r: &Registry, envp: &[String]) {
        assert!(self.count > 0 && self.environments > 0 && !self.commands.is_empty());
        let svc = &s.svc;
        let environments: Vec<_> = (0..self.environments)
            .map(|index| {
                if index == 0 {
                    s.environment.clone()
                } else {
                    let env = svc.env.fork(&s.environment, ForkMode::Shared).unwrap();
                    s.watch_missing(&env);
                    env
                }
            })
            .collect();
        let memory = r.require::<Arc<dyn MemoryAccounting>>();
        let resident_before = memory.snapshot().used_bytes;
        let mut roots = Vec::new();
        let mut counts = Counts::default();
        let sampling = Sampling::completions();
        let clock = &svc.clock;
        let begin = clock.now_ns();
        // Admission finishes for the whole batch before enabling the peer carriers.
        for i in 0..self.count {
            let command = i % self.commands.len();
            let env = &environments[i % environments.len()];
            let argv = &self.commands[command];
            let started = clock.now_ns();
            let id = s.start_program(env, &argv[0], argv, envp, false);
            counts.drain(svc, &sampling, &id, 1);
            roots.push((id, command, started));
        }
        let ready = clock.now_ns();
        let launch_bytes = memory.snapshot().used_bytes as i64 - resident_before as i64;
        s.line(&format!(
            "{} processes ready in {} environments",
            self.count,
            environments.len()
        ));
        let ids: Vec<_> = roots.iter().map(|(id, _, _)| id.clone()).collect();
        let root = &ids[0];
        let workers = Workers::start(&**r.require::<Arc<dyn Carriers>>(), svc, root, self.cpus, &sampling);
        let mut checked = ready;
        let mut pending = ids.clone();
        while !pending.is_empty() {
            let now = clock.now_ns();
            let reconcile = now.saturating_sub(checked) >= 10_000_000;
            if reconcile { checked = now; }
            s.service_missing(&ids, reconcile);
            let task = svc.activities.next((svc.cpu)());
            if reconcile || task.is_none() {
                pending.retain(|id| match &svc.activities.get_shared(id).unwrap().state {
                    State::Ended(EndState::Completed(_)) => false,
                    State::Ended(other) => panic!("Linux root {id} ended {other:?}"),
                    _ => true,
                });
            }
            if let Some(task) = task { svc.activities.execute(&task).unwrap(); }
            counts.drain(svc, &sampling, root, self.cpus);
        }
        workers.join(&mut counts);
        counts.drain(svc, &sampling, root, self.cpus);
        let mut rows = Vec::new();
        let mut last = ready;
        for (id, command, started) in roots {
            let (ended, cpu) = counts.endings.remove(&id).expect("missing root completion measurement");
            let (status, output) = s.result(&id);
            let bytes = svc.objects.read(&output, None).unwrap().data.bytes;
            last = last.max(ended);
            rows.push(json!({"command":command, "status":status, "bytes":bytes,
                "launch_pages":null, "exit_pages":null, "cpu":cpu, "latency_ns":ended-started}));
        }
        s.line(&json!({"processes":rows, "environments":self.environments, "cpus":self.cpus,
            "child_exit_pages":null, "launch_ns":ready-begin, "elapsed_ns":last-begin,
            "launch_guest_bytes":launch_bytes, "text_mappings":null, "text_frames":null,
            "page_census_unavailable":"Private VM page identities and resident mappings are unavailable at launch and exit through the public services.",
            "completion_source":"activity.state.completed",
            "syscalls":counts.calls,"enosys":counts.enosys,"dropped":counts.dropped}).to_string());
    }
}
