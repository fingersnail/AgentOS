//! The dispatcher, object services, Linux loader and ownership tables are real.
//! The host domain accepts initial stack pages. These lifetime tests never run userspace.
use super::*;
use iface_domain::{AddressSpace, Error, Execution, ExecutionFaultCounters, Protection, RegionMode, RegionPage, RegionPageAllocator, Registers, PAGE_SIZE};
use iface_platform::PlatformError;
use iface_serial::{SerialDevice, SerialError};

#[derive(Default)]
struct Host(AtomicU64);

impl Clock for Host {
    fn now_ns(&self) -> u64 { self.0.fetch_add(1, Ordering::Relaxed) }
}
impl Entropy for Host {
    fn fill(&self, bytes: &mut [u8]) -> Result<(), PlatformError> {
        for part in bytes.chunks_mut(8) {
            part.copy_from_slice(&self.now_ns().to_le_bytes()[..part.len()]);
        }
        Ok(())
    }
}
impl SerialDevice for Host {
    fn write(&self, _: &[u8]) -> Result<(), SerialError> { Ok(()) }
    fn try_read(&self) -> Result<Option<u8>, SerialError> { Ok(None) }
}
impl RegionPageAllocator for Host {
    fn zeroed(&self) -> Arc<RegionPage> { Arc::default() }
}
impl Domains for Host {
    fn create(&self) -> Result<Arc<dyn AddressSpace>, Error> {
        Ok(Arc::new(Space { data: ThreadLock::new(BTreeMap::new()), code: ThreadLock::new(BTreeMap::new()) }))
    }
}

struct Space {
    data: ThreadLock<BTreeMap<u64, Arc<RegionPage>>>,
    code: ThreadLock<BTreeMap<u64, Arc<iface_domain::ExecutablePage>>>,
}
impl AddressSpace for Space {
    fn map(&self, base: u64, size: usize, _: Protection, initial: &[u8]) -> Result<(), Error> {
        self.data.with(|pages| {
            for offset in (0..size).step_by(PAGE_SIZE) {
                pages.insert(base + offset as u64, Arc::default());
            }
        });
        self.write(base, initial)
    }
    fn map_region(&self, base: u64, size: usize, _: Protection, _: RegionMode, backing: &[Arc<RegionPage>]) -> Result<(), Error> {
        assert_eq!(size, backing.len() * PAGE_SIZE);
        self.data.with(|pages| {
            for (n, page) in backing.iter().enumerate() {
                pages.insert(base + (n * PAGE_SIZE) as u64, page.clone());
            }
        });
        Ok(())
    }
    fn map_executable(&self, base: u64, len: usize, backing: &[Arc<iface_domain::ExecutablePage>]) -> Result<(), Error> {
        assert_eq!(len, backing.len() * PAGE_SIZE);
        self.code.with(|pages| {
            for (i, pin) in backing.iter().enumerate() {
                pages.insert(base + (i * PAGE_SIZE) as u64, pin.clone());
            }
        });
        Ok(())
    }
    fn unmap(&self, base: u64, size: usize) -> Result<(), Error> {
        self.code.with(|p| p.retain(|va, _| !(*va >= base && *va - base < size as u64)));
        self.data.with(|p| p.retain(|va, _| !(*va >= base && *va - base < size as u64)));
        Ok(())
    }
    fn read(&self, base: u64, bytes: &mut [u8]) -> Result<(), Error> {
        for (n, byte) in bytes.iter_mut().enumerate() {
            let va = base + n as u64;
            let off = va as usize % PAGE_SIZE;
            let key = va - off as u64;
            if let Some(page) = self.data.with(|pages| pages.get(&key).cloned()) {
                *byte = page.range(off, 1)?[0].load(Ordering::Relaxed);
            } else {
                self.code.with(|pages| pages.get(&key).ok_or(Error::Unmapped)?.read_range(off, core::slice::from_mut(byte)))?;
            }
        }
        Ok(())
    }
    fn write(&self, base: u64, bytes: &[u8]) -> Result<(), Error> {
        self.data.with(|pages| {
            for (n, byte) in bytes.iter().enumerate() {
                let va = base + n as u64;
                let offset = va as usize % PAGE_SIZE;
                let p = pages.get(&(va - offset as u64)).ok_or(Error::Unmapped)?;
                p.range(offset, 1)?[0].store(*byte, Ordering::Relaxed);
            }
            Ok(())
        })
    }
    fn execution(self: Arc<Self>, registers: Registers) -> Result<Box<dyn Execution>, Error> {
        Ok(Box::new(Thread(registers, Arc::default())))
    }
    fn destroy(&self) -> Result<(), Error> { Ok(()) }
}

struct Thread(Registers, Arc<ExecutionFaultCounters>);
impl Execution for Thread {
    fn registers(&self) -> Registers { self.0 }
    fn set_registers(&mut self, regs: Registers) -> Result<(), Error> { self.0 = regs; Ok(()) }
    fn fault_counters(&self) -> Arc<ExecutionFaultCounters> { self.1.clone() }
    fn run(&mut self) -> Result<Exit, Error> { panic!("host lifecycle test dispatched userspace") }
}

pub(super) struct Fixture {
    pub linux: Arc<Linux>,
    pub context: CallContext,
    pub env: ObjectId,
    pub program: ObjectVersion,
    _registry: Registry,
}
impl Fixture {
    pub fn new() -> Self {
        let mut r = Registry::default();
        let host = Arc::new(Host::default());
        r.provide::<Arc<dyn Clock>>(host.clone());
        r.provide::<Arc<dyn Entropy>>(host.clone());
        r.provide::<Arc<dyn SerialDevice>>(host.clone());
        r.provide::<Arc<dyn Domains>>(host.clone());
        r.provide::<Arc<dyn RegionPageAllocator>>(host);
        r.provide::<Arc<dyn iface_measure::Measurements>>(Arc::new(agent_measure::Recorder::new(1, 16)));
        agent_services::install(&mut r);
        agent_env::install(&mut r);
        crate::install(&mut r);
        let linux: Arc<Linux> = Arc::clone(r.require());
        linux.activities.set_manual_claims(true);
        let program = linux.import(include_bytes!(concat!(env!("OUT_DIR"), "/hello"))).unwrap();
        let env = linux.env.create().unwrap();
        let agent = ObjectId::generate("agent", linux.entropy.as_ref()).unwrap();
        let controller = linux.programs.register(Program { entry: Entry::Builtin("controller".into()), interfaces: vec![], origin: None, previous: None }).unwrap();
        let activity = linux.activities.create(Start { agent: agent.clone(), program: controller, environment: env.clone(),
            input: None, cause: None, parent: None, resume: ResumeState::System { step: 0, saved: vec![] }
        }).unwrap();
        assert_eq!(linux.activities.next(0).unwrap().id, activity);
        Self { linux, env, program, context: CallContext { agent, activity }, _registry: r }
    }
    pub fn start(&self, caller: &CallContext, env: &ObjectId, version: &ObjectVersion) -> ObjectId {
        self.linux.start(caller, env, version.clone(), &Arguments { argv: vec!["program".into()], envp: vec![] }, None).unwrap()
    }
}
