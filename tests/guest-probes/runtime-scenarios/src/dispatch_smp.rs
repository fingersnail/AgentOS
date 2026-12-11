//! Four-CPU dispatch probe for an isolated scene queue. Read the hardware CPU
//! inside the carrier. The boot thread supplies the platform's completion wait.
use agent_os_activity::dispatch_on;
use alloc::{sync::Arc, vec};
use core::sync::atomic::{AtomicU32, Ordering};
use iface_activity::{
    Activities, Activity, ActivityError, EndState, ResumeState, ScheduleHint, Start, State,
    WaitCondition,
};
use iface_object::ObjectId;
use iface_platform::{Carriers, CpuId, PlatformError};

#[derive(Debug)]
pub enum Error {
    Activity(ActivityError),
    Platform(PlatformError),
    WrongDispatch,
    WrongDependency,
}
impl From<ActivityError> for Error {
    fn from(error: ActivityError) -> Self {
        Self::Activity(error)
    }
}
impl From<PlatformError> for Error {
    fn from(error: PlatformError) -> Self {
        Self::Platform(error)
    }
}

pub struct Evidence {
    pub activities: [ObjectId; 4],
    pub cpus: [CpuId; 4],
    pub resumed_on: CpuId,
}

pub enum Observation<'a> {
    Dispatch(&'a ObjectId, CpuId),
    Wait(&'a ObjectId, &'a ObjectId),
    Finished(&'a ObjectId),
    Released(&'a ObjectId, &'a ObjectId),
}

pub struct Scene<'a> {
    pub activities: Arc<dyn Activities>,
    pub carriers: &'a dyn Carriers,
    pub current_cpu: fn() -> CpuId,
}

impl Scene<'_> {
    fn run_on(
        &self,
        id: &ObjectId,
        cpu: CpuId,
        settle: &mut impl FnMut(),
        action: impl FnOnce(&dyn Activities, Activity) -> Result<(), ActivityError> + Send + 'static,
    ) -> Result<CpuId, Error> {
        self.activities.hint(ScheduleHint {
            activity: id.clone(),
            priority: 1,
            cpu: Some(cpu),
        })?;
        let expected = id.clone();
        let observed = Arc::new(AtomicU32::new(u32::MAX));
        let result = observed.clone();
        let service = self.activities.clone();
        let current_cpu = self.current_cpu;
        dispatch_on(
            self.carriers,
            self.activities.clone(),
            cpu,
            move |activity| {
                let actual = current_cpu();
                if activity.id == expected
                    && actual == cpu
                    && action(service.as_ref(), activity).is_ok()
                {
                    result.store(actual, Ordering::Release);
                }
            },
        )?;
        settle();
        let actual = observed.load(Ordering::Acquire);
        if actual == u32::MAX {
            Err(Error::WrongDispatch)
        } else {
            Ok(actual)
        }
    }

    pub fn run(&self, template: Start, settle: impl FnMut()) -> Result<Evidence, Error> {
        self.run_observed(template, settle, |_| {})
    }
    pub fn run_observed(
        &self,
        template: Start,
        settle: impl FnMut(),
        observe: impl FnMut(Observation<'_>),
    ) -> Result<Evidence, Error> {
        self.run_observed_on(template, 4, settle, observe)
    }

    /// Four activities exercise a dependency. They share carriers on small
    /// guests, and the waiter resumes on the last online CPU.
    pub fn run_observed_on(
        &self,
        template: Start,
        cpu_count: u32,
        mut settle: impl FnMut(),
        mut observe: impl FnMut(Observation<'_>),
    ) -> Result<Evidence, Error> {
        if cpu_count == 0 {
            return Err(PlatformError::InvalidCpu.into());
        }
        let d = self.activities.as_ref();
        let ids = [
            d.create(template.clone())?,
            d.create(template.clone())?,
            d.create(template.clone())?,
            d.create(template)?,
        ];
        let dependency = ids[1].clone();
        let saved = ResumeState::System {
            step: 1,
            saved: vec![4, 3],
        };
        let position = saved.clone();
        let mut cpus = [0; 4];
        cpus[0] = self.run_on(&ids[0], 0, &mut settle, move |service, a| {
            service.wait(&a.id, position, WaitCondition::Activity(dependency))
        })?;
        if !d
            .graph()
            .dependencies
            .contains(&(ids[0].clone(), ids[1].clone()))
            || d.ready_queue().contains(&ids[0])
        {
            return Err(Error::WrongDependency);
        }
        observe(Observation::Dispatch(&ids[0], cpus[0]));
        observe(Observation::Wait(&ids[0], &ids[1]));
        for i in 1..4 {
            cpus[i] = self.run_on(
                &ids[i],
                i as CpuId % cpu_count,
                &mut settle,
                |service, a| service.finish(&a.id, EndState::Completed(None)),
            )?;
            observe(Observation::Dispatch(&ids[i], cpus[i]));
            if i == 1 {
                if !matches!(d.get(&ids[1])?.state, State::Ended(_))
                    || d.get(&ids[0])?.state != State::Ready
                {
                    return Err(Error::WrongDependency);
                }
                observe(Observation::Finished(&ids[1]));
                observe(Observation::Released(&ids[0], &ids[1]));
            }
        }
        if d.get(&ids[0])?.state != State::Ready || !d.graph().dependencies.is_empty() {
            return Err(Error::WrongDependency);
        }
        let resumed_on = self.run_on(&ids[0], cpu_count - 1, &mut settle, move |service, a| {
            if a.resume != saved {
                return Err(ActivityError::InvalidTransition);
            }
            service.finish(&a.id, EndState::Completed(None))
        })?;
        observe(Observation::Dispatch(&ids[0], resumed_on));
        Ok(Evidence {
            activities: ids,
            cpus,
            resumed_on,
        })
    }
}
