use std::{
    collections::BTreeMap,
    fmt,
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver, Sender},
    },
    thread,
    time::Duration,
};

use super::host::System;
use iface_context::{Part, SegmentKind};
use iface_display::*;
use iface_display::gateway::{CommandError, GatewayCommand, Update};
use iface_environment::{Implementor, Interface, Signature, Target, TargetKind, ValueType};
use iface_event::{Delivery, Subscription};
use iface_http::SocketMessage;
use iface_kernel::{Call, CallContext, CallError, CallOutcome, KernelInterface, Value};
use iface_object::{ContentHash, ObjectError, ObjectId, ObjectVersion};
use serde::Deserialize;
use webgw::{
    protocol::{BrowserAction, Uploads, receive},
    records::WebRecords,
};

const CATEGORIES: [(&str, &str); 3] = [("letters", "Letters"), ("numbers", "Numbers"), ("other", "Other")];

struct Sample {
    handoff: Handoff,
    text: String,
    counts: [u64; 3],
}

#[derive(Default)]
struct ChartKernel(Mutex<BTreeMap<String, Arc<Sample>>>);

impl KernelInterface for ChartKernel {
    fn invoke(&self, _: &CallContext, call: Call) -> Result<CallOutcome, CallError> {
        let map = self.0.lock().unwrap();
        let sample = map.get(&call.name).ok_or(CallError::UnknownInterface)?;
        let mut values = vec![Value::Text(sample.text.clone())];
        values.extend(sample.counts.map(Value::U64));
        Ok(CallOutcome::Returned(values))
    }
}

enum Failure {
    Object(ObjectError),
    Message(&'static str),
    Call(CallError),
}
impl From<ObjectError> for Failure {
    fn from(e: ObjectError) -> Self {
        Self::Object(e)
    }
}
impl From<CallError> for Failure {
    fn from(e: CallError) -> Self {
        Self::Call(e)
    }
}
impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Object(e) => write!(f, "Object operation failed ({e:?})"),
            Self::Call(CallError::UnknownInterface) => f.write_str("The environment is not bound to this interface"),
            Self::Call(e) => write!(f, "Show call failed ({e:?})"),
            Self::Message(s) => f.write_str(s),
        }
    }
}

struct Work {
    sample: Arc<Sample>,
    progress: ObjectVersion,
    selection: u64,
}
pub type SharedEcho = Arc<Mutex<Echo>>;

pub struct Echo {
    system: System,
    kernel: Arc<ChartKernel>,
    chat: ObjectId,
    owner: ObjectId,
    package: ContentHash,
    display: Option<ObjectId>,
    samples: BTreeMap<u64, Arc<Sample>>,
    selection: u64,
    next_peer: u64,
    peers: BTreeMap<u64, (Sender<Update>, Uploads)>,
    upload_budget: Arc<std::sync::atomic::AtomicUsize>,
}

fn id(kind: &str, n: u128) -> ObjectId {
    ObjectId {
        kind: kind.into(),
        random: n,
    }
}
fn payload(text: String) -> TextOutput {
    TextOutput {
        text,
        displays: vec![],
    }
}
fn link(revision: ObjectVersion) -> DisplayLink {
    DisplayLink {
        revision,
        title: "Character Distribution".into(),
    }
}

impl Echo {
    pub fn new() -> Result<Self, ObjectError> {
        let kernel = Arc::new(ChartKernel::default());
        let system = System::mount(kernel.clone())?;
        let chat = system.records.create_conversation()?;
        let owner = id("agent", 1); // stand-in for the echo Agent's runtime identity
        system
            .records
            .events
            .subscribe(Subscription::messages_to(
                id("subscription", 1),
                owner.clone(),
            ))
            .map_err(|_| ObjectError::Conflict)?;
        let files: [(&str, &str, &[u8]); 3] = [
            (
                "index.html",
                "text/html; charset=utf-8",
                include_bytes!("../chart/index.html"),
            ),
            (
                "chart.css",
                "text/css; charset=utf-8",
                include_bytes!("../chart/chart.css"),
            ),
            (
                "chart.js",
                "text/javascript; charset=utf-8",
                include_bytes!("../chart/chart.js"),
            ),
        ];
        let package = system.records.pack(
            files
                .into_iter()
                .map(|(path, mime, body)| {
                    (
                        path.into(),
                        DisplayAsset {
                            media_type: mime.into(),
                            body: body.into(),
                        },
                    )
                })
                .collect(),
        )?;
        Ok(Self {
            system,
            kernel,
            chat,
            owner,
            package,
            display: None,
            samples: BTreeMap::new(),
            selection: 0,
            next_peer: 0,
            peers: BTreeMap::new(),
            upload_budget: Default::default(),
        })
    }

    pub fn records(&self) -> &WebRecords {
        &self.system.records
    }
    pub fn subscribe(&mut self) -> Result<(u64, Receiver<Update>), ObjectError> {
        let (tx, rx) = mpsc::channel();
        for row in self.records().snapshot(&self.chat)? {
            tx.send(row).expect("new receiver");
        }
        self.next_peer += 1;
        self.peers.insert(self.next_peer, (tx, Uploads::new(self.upload_budget.clone())));
        Ok((self.next_peer, rx))
    }
    pub fn unsubscribe(&mut self, peer: u64) {
        self.peers.remove(&peer);
    }
    fn broadcast(&mut self, event: Update) {
        self.peers.retain(|_, (tx, _)| tx.send(event.clone()).is_ok());
    }

    fn project(
        &mut self,
        handoff: &Handoff,
        kind: ProjectionKind,
        previous: Option<&ObjectVersion>,
        out: TextOutput,
    ) -> Result<ObjectVersion, ObjectError> {
        let version = self.records().write_output(previous, out.clone())?;
        self.records().project_version(VersionedProjection {
            handoff: handoff.clone(),
            kind: kind.clone(),
            content: version.clone(),
        })?;
        self.broadcast(Update::Projection {
            message: handoff.message.clone(),
            output: version.clone(),
            kind,
            text: out.text,
            displays: out.displays,
        });
        Ok(version)
    }

    fn start(&mut self, text: String) -> Result<Work, ObjectError> {
        let message = self.records().message(&self.chat, &text)?;
        self.broadcast(Update::Original {
            message: message.clone(),
            text: text.clone(),
        });
        let input = self.system.contexts.create(SegmentKind::Reference)?;
        self.system
            .contexts
            .append(&input, Part::Object(message.clone()))?;
        let handoff = Handoff {
            message,
            recipient: self.owner.clone(),
            input,
        };
        self.records().handoff(handoff.clone())?;
        let mut counts = [0; 3];
        for c in text.chars() {
            counts[if c.is_alphabetic() {
                0
            } else if c.is_numeric() {
                1
            } else {
                2
            }] += 1;
        }
        let progress = self.project(
            &handoff,
            ProjectionKind::Progress,
            None,
            payload("Counting characters...".into()),
        )?;
        self.selection += 1;
        Ok(Work {
            sample: Arc::new(Sample {
                handoff,
                text,
                counts,
            }),
            progress,
            selection: self.selection,
        })
    }

    fn select(&mut self, display: Option<ObjectVersion>) -> Result<(), ObjectError> {
        match &display {
            Some(rev) => self.records().select(&self.chat, rev.clone())?,
            None => self.records().clear_selection(&self.chat)?,
        }
        self.selection += 1;
        self.broadcast(Update::Current {
            display: display.map(link),
        });
        Ok(())
    }

    fn publish(&mut self, sample: Arc<Sample>) -> Result<DisplayLink, Failure> {
        // Each revision binds the stable name chart.data to that input's data.
        let name = format!("preview.chart.{:032x}", sample.handoff.input.random);
        let env = self
            .records()
            .environments
            .create()
            .map_err(|_| Failure::Message("Unable to create presentation environment"))?;
        let slot = self
            .records()
            .environments
            .declare(&env, "chart.data", TargetKind::Interface, None)
            .map_err(|_| Failure::Message("Cannot declare display interface"))?;
        self.records()
            .environments
            .bind(
                &env,
                slot,
                Target::Interface(Interface {
                    signature: Signature {
                        parameters: vec![],
                        returns: vec![
                            ValueType::Text,
                            ValueType::U64,
                            ValueType::U64,
                            ValueType::U64,
                        ],
                    },
                    implementor: Implementor::Kernel { name: name.clone() },
                }),
            )
            .map_err(|_| Failure::Message("Cannot bind display interface"))?;
        let display =
            self.records()
                .publish(&self.owner, &env, self.package, self.display.as_ref())?;
        self.display = Some(display.revision.id.clone());
        self.samples
            .insert(display.revision.version, sample.clone());
        self.kernel.0.lock().unwrap().insert(name, sample);
        Ok(link(display.revision))
    }

    fn finish(&mut self, work: Work, reply: &ObjectVersion) -> Result<(), Failure> {
        let sample = &work.sample;
        let link = self.publish(sample.clone())?;
        self.project(
            &sample.handoff,
            ProjectionKind::Progress,
            Some(&work.progress),
            payload("Character statistics completed".into()),
        )?;
        self.project(
            &sample.handoff,
            ProjectionKind::Reply,
            Some(reply),
            TextOutput {
                text: format!("Received: {}", sample.text),
                displays: vec![link.clone()],
            },
        )?;
        if work.selection == self.selection {
            self.select(Some(link.revision))?;
        }
        Ok(())
    }

    fn click(&mut self, interaction: Interaction) -> Result<(), Failure> {
        #[derive(Deserialize)]
        struct Pick {
            category: String,
        }
        self.records().interact(interaction)?;
        let event = self
            .records()
            .events
            .drain(&self.owner, Delivery::Wake, 1)
            .pop()
            .ok_or(Failure::Message("Event not delivered"))?;
        let picked = event
            .attributes
            .iter()
            .any(|a| a.name == "operation" && a.value == Value::Text("pick".into()));
        if !picked {
            return Err(Failure::Message("Unknown display operation"));
        }
        let version = event
            .attributes
            .iter()
            .find_map(|a| match (&*a.name, &a.value) {
                ("version", Value::U64(v)) => Some(*v),
                _ => None,
            })
            .ok_or(Failure::Message("Version missing"))?;
        let Value::Text(body) = event.content else {
            return Err(Failure::Message("Operation content is invalid"));
        };
        let pick: Pick =
            serde_json::from_str(&body).map_err(|_| Failure::Message("Please select character category"))?;
        let i = CATEGORIES
            .iter()
            .position(|(key, _)| *key == pick.category)
            .ok_or(Failure::Message("Unknown character category"))?;
        let sample = self
            .samples
            .get(&version)
            .cloned()
            .ok_or(Failure::Object(ObjectError::NotFound))?;
        self.project(
            &sample.handoff,
            ProjectionKind::Reply,
            None,
            payload(format!(
                "This message's \"{}\" has {} characters.",
                CATEGORIES[i].1, sample.counts[i]
            )),
        )?;
        Ok(())
    }
    fn execute(&mut self, command: GatewayCommand) -> Result<(Vec<Value>, Option<Work>), Failure> {
        match command {
            GatewayCommand::Message { text, files } if files.is_empty() => return Ok((vec![], Some(self.start(text)?))),
            GatewayCommand::Select(display) => self.select(display)?,
            GatewayCommand::Interact(input) => self.click(input)?,
            GatewayCommand::Call { display, call } => {
                match self.records().invoke(&display, &id("activity", 1), call)? {
                    CallOutcome::Returned(values) => return Ok((values, None)),
                    CallOutcome::Pending(_) => {
                        return Err(Failure::Message("The example interface only provides immediate results"));
                    }
                }
            }
            _ => return Err(Failure::Message("This example only accepts text and display operations")),
        }
        Ok((vec![], None))
    }
    fn request(&mut self, peer: u64, msg: SocketMessage) -> Option<Work> {
        let current = self.records().current(&self.chat);
        let (_, uploads) = self.peers.get_mut(&peer)?;
        let parsed = receive(msg, |display| {
            current.map(|d| d.as_ref().map(|d| &d.revision) == Some(display))
                .map_err(|e| CommandError::new(None, &format!("Read display failed ({e:?})")))
        }, uploads);
        let (event, work) = match parsed {
            Ok(Some((request, BrowserAction::Acknowledge))) => (Update::Result { request, values: vec![] }, None),
            Ok(Some((request, BrowserAction::Execute(command)))) => match self.execute(command) {
                Ok((values, work)) => (Update::Result { request, values }, work),
                Err(e) => (Update::Error(CommandError::new(Some(request), &e.to_string())), None),
            },
            Ok(None) => return None,
            Err(error) => (Update::Error(error), None),
        };
        if let Some((tx, _)) = self.peers.get(&peer) {
            let _ = tx.send(event);
        }
        work
    }
}

pub fn submit(shared: &SharedEcho, peer: u64, msg: SocketMessage) {
    let work = shared.lock().unwrap().request(peer, msg);
    if let Some(work) = work {
        let shared = shared.clone();
        thread::spawn(move || {
            let run = || -> Result<(), Failure> {
                thread::sleep(Duration::from_millis(140));
                let start: String = work
                    .sample
                    .text
                    .chars()
                    .take(work.sample.text.chars().count() / 2)
                    .collect();
                let reply = shared.lock().unwrap().project(
                    &work.sample.handoff,
                    ProjectionKind::Reply,
                    None,
                    payload(format!("Received: {start}")),
                )?;
                thread::sleep(Duration::from_millis(180));
                shared.lock().unwrap().finish(work, &reply)
            };
            if let Err(e) = run() {
                shared
                    .lock()
                    .unwrap()
                    .broadcast(Update::Error(CommandError::new(None, &e.to_string())));
            }
        });
    }
}
