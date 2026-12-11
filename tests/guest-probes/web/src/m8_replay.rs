//! Timed live projections on the regular WebSocket gateway while another peer replays.
use agent_assembly::Registry;
use agent_base::sync::ThreadLock;
use alloc::{
    collections::{BTreeMap, VecDeque},
    format,
    string::String,
    sync::Arc,
    vec,
    vec::Vec,
};
use iface_context::{Contexts, Part, SegmentKind};
use iface_display::gateway::{BrowserReply, GatewayCommand, GatewaySession, ProjectionDelivery, Update};
use iface_display::{
    ConversationOutputs, ConversationRecords, Conversations, Handoff,
    ProjectionKind, TextOutput, VersionedProjection,
};
use iface_object::{ObjectId, ObjectVersion};
use iface_platform::{BootConfig, Clock, Locked};
use iface_serial::SerialDevice;
use web_agent_m8::samples;
use webgw::records::WebRecords;

const HISTORY: usize = 1000;

struct Pending {
    start: u64,
    seq: usize,
    replay: Option<u64>,
}

struct Sample {
    ns: u64,
    cpu: u32,
    errors: u64,
    replay: Option<u64>,
}

#[derive(Default)]
struct State {
    observer: Option<u64>,
    history: BTreeMap<u64, usize>,
    pending: BTreeMap<u128, Pending>,
    rows: [Vec<Sample>; 2],
}

struct Probe {
    clock: Arc<dyn Clock>,
    cpu: fn() -> u32,
    state: ThreadLock<State>,
}

impl Probe {
    fn projection_written(&self, peer: u64, output: &ObjectVersion, live: bool) {
        let end = self.clock.now_ns();
        self.state.with(|s| {
            if !live {
                s.observer.get_or_insert(peer);
                *s.history.entry(peer).or_default() += 1;
            } else if s.observer == Some(peer) {
                let p = s
                    .pending
                    .remove(&output.id.random)
                    .expect("unexpected live projection");
                let overlaps = p
                    .replay
                    .is_none_or(|id| (1..HISTORY).contains(&s.history[&id]));
                let rows = &mut s.rows[usize::from(p.replay.is_some())];
                rows.push(Sample {
                    ns: end - p.start,
                    cpu: (self.cpu)(),
                    errors: u64::from(p.seq != rows.len() || !overlaps),
                    replay: p.replay,
                });
            }
        });
    }
}

fn text(value: String) -> TextOutput {
    TextOutput {
        text: value,
        displays: Vec::new(),
    }
}

pub(super) fn run(r: &Registry) {
    let records = r.require::<Arc<WebRecords>>();
    let contexts = r.require::<Arc<dyn Contexts>>();
    let serial = r.require::<Arc<dyn SerialDevice>>();
    let nonce = r.require::<Arc<dyn BootConfig>>().get("M8_NONCE").unwrap();
    let count = samples::count(r);
    let chat = records.create_conversation().unwrap();
    let message = records.message(&chat, "M8 replay").unwrap();
    let input = contexts.create(SegmentKind::Reference).unwrap();
    contexts
        .append(&input, Part::Object(message.clone()))
        .unwrap();
    let handoff = Handoff {
        message: message.clone(),
        recipient: ObjectId {
            kind: "agent".into(),
            random: u128::from_le_bytes(samples::nonce(r)),
        },
        input,
    };
    records.handoff(handoff.clone()).unwrap();
    for i in 0..HISTORY {
        let content = records
            .write_output(None, text(format!("m8-{nonce}-history-{i}")))
            .unwrap();
        records
            .project_version(VersionedProjection {
                handoff: handoff.clone(),
                kind: ProjectionKind::Reply,
                content,
            })
            .unwrap();
    }
    let probe = Arc::new(Probe {
        clock: Arc::clone(r.require()),
        cpu: *r.require(),
        state: ThreadLock::new(State::default()),
    });
    let mut gateway = web_agent_assembly::open_gateway(r, chat);
    let observer = probe.clone();
    gateway.observe_projections(move |peer, output, live| {
        observer.projection_written(peer, output, live)
    });
    let mut queue = VecDeque::new();
    let mut phase = 0;
    let mut after = 0;
    let mut next = [0usize; 2];
    let mut line = Vec::new();
    let done = format!("m8 peer-done {nonce}");
    let prefix = format!("m8-{nonce} ");
    serial
        .write(format!("m8 peer-ready {nonce} m8-peer-replay\n").as_bytes())
        .unwrap();
    'serve: loop {
        gateway
            .poll_commands(&mut |request| {
                let GatewayCommand::Message { text: command, files } = request else {
                    return Err("expected M8 message".into());
                };
                if !files.is_empty() { return Err("expected M8 text".into()); }
                let args: Vec<_> = command
                    .strip_prefix(&prefix)
                    .ok_or("invalid nonce")?
                    .split_whitespace()
                    .collect();
                let [label, first, size] = &args[..] else {
                    return Err("invalid M8 window".into());
                };
                phase = match *label {
                    "baseline" => 0,
                    "overlap" => 1,
                    _ => return Err("invalid M8 phase".into()),
                };
                let first = first.parse::<usize>().map_err(|_| "invalid first")?;
                let n = size.parse::<usize>().map_err(|_| "invalid count")?;
                assert!(queue.is_empty() && first == next[phase] && n > 0 && n <= count - first);
                next[phase] += n;
                after = probe.state.with(|s| *s.history.last_key_value().unwrap().0);
                for seq in first..first + n {
                    let label = format!("m8-{nonce}-{label}-{seq}");
                    // Stage real output versions outside delivery timing. The fixed
                    // conversation snapshot contains the same 1000 outputs on every reconnect.
                    let revision = records.write_output(None, text(label.clone())).unwrap();
                    queue.push_back((
                        seq,
                        revision.id.random,
                        Update::Projection {
                            message: message.clone(),
                            output: revision,
                            kind: ProjectionKind::Reply,
                            text: label,
                            displays: Vec::new(),
                        },
                    ));
                }
                Ok(BrowserReply::Ready(vec![]))
            })
            .unwrap();
        if !queue.is_empty() {
            let replay = probe.state.with(|s| {
                s.history
                    .last_key_value()
                    .and_then(|(&id, &n)| (id > after && n >= 64).then_some(id))
            });
            if phase == 0 || replay.is_some() {
                let (seq, id, update) = queue.pop_front().unwrap();
                let start = probe.clock.now_ns();
                probe.state.with(|s| {
                    s.pending.insert(
                        id,
                        Pending {
                            start,
                            seq,
                            replay: replay.filter(|_| phase == 1),
                        },
                    )
                });
                gateway.broadcast(&update).unwrap();
            }
        }
        while let Some(b) = serial.try_read().unwrap() {
            if b == b'\n' || b == b'\r' {
                if line == done.as_bytes() {
                    break 'serve;
                }
                line.clear();
            } else {
                line.push(b);
            }
        }
        agent_base::carriers::yield_to_ready();
    }
    assert_eq!(gateway.peer_errors(), 0);
    let mut frame = samples::Frame::new(r, 4, count);
    let state = probe.state.with(core::mem::take);
    assert!(state.pending.is_empty() && state.history.values().all(|&n| n == HISTORY));
    assert_eq!([state.rows[0].len(), state.rows[1].len()], [count; 2]);
    for (base, overlap) in state.rows[0].iter().zip(&state.rows[1]) {
        frame.push(0, overlap.cpu, overlap.ns);
        frame.push(1, base.cpu, base.ns);
        frame.push(
            2,
            overlap.cpu,
            state.history[&overlap.replay.unwrap()] as u64,
        );
        frame.push(3, overlap.cpu, overlap.errors + base.errors);
    }
    frame.finish();
}
