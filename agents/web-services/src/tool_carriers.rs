//! Keep an admitted tool request when the platform temporarily runs out of carrier slots.
use agent_base::sync::ThreadLock;
use alloc::{boxed::Box, collections::VecDeque, sync::Arc};
use iface_platform::{Carriers, CpuId, Locked, PlatformError};

type Step = Box<dyn FnOnce() + Send>;

struct Job {
    preferred: CpuId,
    step: ThreadLock<Option<Step>>,
}

impl Job {
    fn run(&self) {
        let step = self.step.with(Option::take).expect("tool runs once");
        step();
    }
}

struct ToolCarriers {
    platform: Arc<dyn Carriers>,
    waiting: ThreadLock<VecDeque<Arc<Job>>>,
    #[cfg(target_os = "none")]
    ready: agent_base::carriers::Event,
}

impl ToolCarriers {
    fn new(platform: Arc<dyn Carriers>) -> Self {
        Self {
            platform,
            waiting: ThreadLock::new(VecDeque::new()),
            #[cfg(target_os = "none")]
            ready: agent_base::carriers::Event::new(),
        }
    }

    fn post(&self, job: &Arc<Job>) -> Result<(), PlatformError> {
        let runner = job.clone();
        self.platform
            .dispatch_any(job.preferred, Box::new(move || runner.run()))
    }

    /// Only the relief carrier drains this FIFO. A rejected publication has
    /// not run the closure, so it is safe to offer the very same job again.
    fn retry(&self) -> bool {
        while let Some(job) = self.waiting.with(VecDeque::pop_front) {
            match self.post(&job) {
                Ok(()) => {}
                Err(PlatformError::Busy) => {
                    self.waiting.with(|queue| queue.push_front(job));
                    return true;
                }
                // The caller already holds a pending request. This service
                // has its own carrier stack and a movable job can run here.
                Err(_) => job.run(),
            }
        }
        false
    }

    #[cfg(target_os = "none")]
    fn serve(&self) {
        loop {
            let generation = self.ready.generation();
            if self.waiting.with(|queue| queue.is_empty()) {
                self.ready.wait(generation);
            } else {
                agent_base::carriers::wait_for_capacity_if(|| self.retry());
            }
        }
    }
}

impl Carriers for ToolCarriers {
    fn dispatch(&self, cpu: CpuId, step: Step) -> Result<(), PlatformError> {
        self.platform.dispatch(cpu, step)
    }

    fn dispatch_service(&self, cpu: CpuId, step: Step) -> Result<(), PlatformError> {
        self.platform.dispatch_service(cpu, step)
    }

    fn dispatch_any(&self, preferred: CpuId, step: Step) -> Result<(), PlatformError> {
        let job = Arc::new(Job {
            preferred,
            step: ThreadLock::new(Some(step)),
        });
        match self.post(&job) {
            Err(PlatformError::Busy) => {
                self.waiting.with(|queue| queue.push_back(job));
                #[cfg(target_os = "none")]
                self.ready.signal();
                Ok(())
            }
            result => result,
        }
    }
}

#[cfg(target_os = "none")]
pub fn start(platform: Arc<dyn Carriers>) -> Result<Arc<dyn Carriers>, PlatformError> {
    let tools = Arc::new(ToolCarriers::new(platform));
    let service = tools.clone();
    tools.platform.dispatch_service(
        agent_base::smp::current(),
        Box::new(move || service.serve()),
    )?;
    Ok(tools)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    struct Platform(ThreadLock<Result<(), PlatformError>>);

    impl Carriers for Platform {
        fn dispatch(&self, _: CpuId, step: Step) -> Result<(), PlatformError> {
            self.0.with(|state| *state)?;
            step();
            Ok(())
        }
    }

    #[test]
    fn temporary_refusal_keeps_each_unstarted_job_until_it_can_run() {
        let platform = Arc::new(Platform(ThreadLock::new(Err(PlatformError::Busy))));
        let tools = ToolCarriers::new(platform.clone());
        let ran = Arc::new(ThreadLock::new(Vec::new()));
        for id in 0..3 {
            let ran = ran.clone();
            tools
                .dispatch_any(id, Box::new(move || ran.with(|v| v.push(id))))
                .unwrap();
        }
        assert!(tools.retry());
        assert!(ran.with(|v| v.is_empty()));
        platform.0.with(|state| *state = Ok(()));
        assert!(!tools.retry());
        assert!(!tools.retry());
        assert_eq!(ran.with(|v| v.clone()), [0, 1, 2]);
    }

    #[test]
    fn terminal_refusal_only_runs_work_already_accepted() {
        let platform = Arc::new(Platform(ThreadLock::new(Err(PlatformError::Busy))));
        let tools = ToolCarriers::new(platform.clone());
        let ran = Arc::new(ThreadLock::new(0));
        let count = ran.clone();
        tools
            .dispatch_any(0, Box::new(move || count.with(|v| *v += 1)))
            .unwrap();
        platform
            .0
            .with(|state| *state = Err(PlatformError::InvalidCpu));
        assert_eq!(
            tools.dispatch_any(99, Box::new(|| panic!())),
            Err(PlatformError::InvalidCpu)
        );
        assert!(!tools.retry());
        assert_eq!(ran.with(|v| *v), 1);
    }
}
