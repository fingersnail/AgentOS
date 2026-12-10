//! Activity-owned turn state. A live context writer is indexed weakly until
//! its turn finishes or the activity collector drops its attachment.
use agent_base::sync::ThreadLock;
use alloc::{
    collections::{BTreeMap, VecDeque},
    string::String,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::sync::atomic::AtomicBool;
use iface_event::Event;
use iface_kernel::Value;
use iface_model::ModelIo;
use iface_object::ObjectId;
use iface_platform::Locked;

#[derive(Clone, Eq, PartialEq)]
pub(crate) struct Invocation {
    pub id: String,
    pub name: String,
    pub args: Result<Vec<Value>, String>,
}

#[derive(Clone, Eq, PartialEq)]
pub(crate) struct Offered {
    pub slot: u32,
    pub kernel: Option<String>,
}

#[derive(Clone, Eq, PartialEq)]
pub(crate) enum Phase {
    Queued,
    Model(ObjectId),
    Interface(ObjectId),
    Complete,
    Failed(String),
}

#[derive(Clone, Eq, PartialEq)]
pub(crate) struct Turn {
    pub parent_context: Option<ObjectId>,
    pub context: ObjectId,
    pub agent: ObjectId,
    pub activity: ObjectId,
    pub environment: ObjectId,
    pub source: ObjectId,
    // Keep unconsumed wakes across interface and model waits. A run of events
    // for one origin can share a model turn and its reply destination.
    pub wakes: Arc<[(ObjectId, Event)]>,
    pub next_wake: usize,
    pub round: u64,
    pub failures: u16,
    pub tool_batch_succeeded: bool,
    pub offered: BTreeMap<String, Offered>,
    pub calls: VecDeque<Invocation>,
    pub phase: Phase,
}

type WriterKey = (usize, ObjectId);
static WRITERS: ThreadLock<BTreeMap<WriterKey, Weak<SavedTurn>>> = ThreadLock::new(BTreeMap::new());

pub(super) struct SavedTurn {
    // Distinct activity services (including independent kernel instances) can
    // issue identical object ids.
    domain: usize,
    pub activity: ObjectId,
    model: Weak<dyn ModelIo>,
    fork: ThreadLock<Option<(Weak<dyn iface_object::Objects>, ObjectId)>>,
    pub stepping: AtomicBool,
    turn: ThreadLock<Option<Arc<Turn>>>,
}

impl SavedTurn {
    pub(super) fn new(domain: usize, activity: ObjectId, model: Weak<dyn ModelIo>) -> Self {
        #[cfg(feature = "observations")]
        LIVE_TURNS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        Self {
            domain,
            activity,
            model,
            fork: ThreadLock::new(None),
            stepping: AtomicBool::new(false),
            turn: ThreadLock::new(None),
        }
    }
    pub(super) fn own_fork(&self, objects: &Arc<dyn iface_object::Objects>, id: &ObjectId) {
        self.fork
            .with(|slot| *slot = Some((Arc::downgrade(objects), id.clone())));
    }
    pub(super) fn release_fork(&self) -> Result<(), String> {
        let Some((store, id)) = self.fork.with(Option::take) else {
            return Ok(());
        };
        if let Some(objects) = store.upgrade() {
            match objects.delete(&id) {
                Ok(()) | Err(iface_object::ObjectError::NotFound) => {}
                Err(error) => {
                    self.fork.with(|slot| *slot = Some((store, id)));
                    return Err(super::failure(error));
                }
            }
        }
        Ok(())
    }
    pub(super) fn load(&self) -> Option<Arc<Turn>> {
        self.turn.with(|turn| turn.clone())
    }
    pub(super) fn save(&self, turn: Turn, observer: &dyn super::Observer) {
        let turn = Arc::new(turn);
        agent_base::timing::mark(
            "turn.save_begin",
            turn.activity.random as u64,
            turn.round as u64,
        );
        drop(self.turn.with(|current| current.replace(turn.clone())));
        observer.snapshot_published(&self.activity);
        if matches!(turn.phase, Phase::Complete | Phase::Failed(_)) {
            self.release(&turn.context);
        }
        agent_base::timing::mark(
            "turn.save_end",
            turn.activity.random as u64,
            turn.round as u64,
        );
    }
    pub(super) fn writer(&self, context: &ObjectId) -> Option<Arc<Self>> {
        WRITERS.with(|all| {
            all.get(&(self.domain, context.clone()))
                .and_then(Weak::upgrade)
        })
    }
    pub(super) fn claim(self: &Arc<Self>, context: &ObjectId) {
        WRITERS.with(|all| all.insert((self.domain, context.clone()), Arc::downgrade(self)));
    }
    pub(super) fn release(&self, context: &ObjectId) {
        let key = (self.domain, context.clone());
        WRITERS.with(|all| {
            if all
                .get(&key)
                .is_some_and(|w| core::ptr::eq(w.as_ptr(), self))
            {
                all.remove(&key);
            }
        });
    }
    pub(super) fn abandon(&self, turn: &Turn) {
        if let Phase::Model(id) = &turn.phase
            && let Some(model) = self.model.upgrade()
        {
            let _ = model.cancel(id);
        }
    }

    pub(super) fn retire_ended_writer(&self, context: &ObjectId) {
        if let Some(turn) = self.turn.with(Option::take) {
            self.abandon(&turn);
        }
        self.release(context);
    }
}

impl Drop for SavedTurn {
    fn drop(&mut self) {
        #[cfg(feature = "observations")]
        LIVE_TURNS.fetch_sub(1, core::sync::atomic::Ordering::Relaxed);
        if let Some(turn) = self.load() {
            self.release(&turn.context);
            self.abandon(&turn);
        }
        let _ = self.release_fork();
    }
}

#[cfg(feature = "observations")]
static LIVE_TURNS: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

#[cfg(feature = "observations")]
pub fn journal_usage() -> (usize, usize) {
    (LIVE_TURNS.load(core::sync::atomic::Ordering::Relaxed), WRITERS.with(|writers| writers.len()))
}
