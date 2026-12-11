use super::samples;
use agent_assembly::Registry;
use agent_base::{carriers, smp, sync::ThreadLock};
use alloc::{format, string::String, sync::Arc, vec, vec::Vec};
use iface_context::{Contexts, Part, Segment, SegmentKind};
use iface_environment::Environments;
use iface_model::{ModelIo, Request, Chunk};
use iface_object::ObjectId;
use iface_platform::{BootConfig, Locked};
use iface_serial::SerialDevice;

const TOKENS: usize = 32;
const WIDTH: usize = 8;

struct Observation {
    cpu: u32,
    ns: u64,
    missing: usize,
    unordered: bool,
    changed_carrier: bool,
}

struct Probe {
    contexts: Arc<dyn Contexts>,
    context: ObjectId,
    expected: Arc<String>,
    due: usize,
    pending: Option<(u64, u64)>,
    rows: Vec<Observation>,
}

static ACTIVE: ThreadLock<Option<Probe>> = ThreadLock::new(None);

/// Called by the installed model scheduler on its normal polling carriers.
/// A text batch precedes exactly one append. Its storage interval ends before
/// this independent read of the now-visible context.
pub fn mark(kind: &'static str, request: u64, value: u64) {
    if kind == "model.text_batch" {
        ACTIVE.with(|active| {
            let probe = active.as_mut().unwrap();
            probe.due += value as usize;
            assert!(
                probe
                    .pending
                    .replace((request, carriers::current_key()))
                    .is_none()
            );
        });
        return;
    }
    if kind != "call.store_ns" {
        return;
    }
    let read = ACTIVE.with(|active| {
        let p = active.as_mut()?;
        let (id, start) = p.pending?;
        if id != request {
            return None;
        }
        p.pending = None;
        Some((
            p.contexts.clone(),
            p.context.clone(),
            p.expected.clone(),
            p.due,
            start,
        ))
    });
    let Some((contexts, context, expected, due, start)) = read else {
        return;
    };
    let cpu = smp::current();
    let changed_carrier = start != carriers::current_key();
    let view = contexts.view(&context, &[1]).unwrap();
    let [Segment::Open(tail)] = view.segments.as_slice() else {
        panic!("model output segment missing")
    };
    let mut visible = String::new();
    for part in &tail.parts {
        let Part::Text(text) = part else {
            panic!("unexpected model output")
        };
        visible.push_str(text);
    }
    let expected = &expected.as_bytes()[..due * WIDTH];
    let row = Observation {
        cpu,
        ns: value,
        changed_carrier,
        missing: expected.len().saturating_sub(visible.len()).div_ceil(WIDTH),
        unordered: !expected.starts_with(visible.as_bytes()),
    };
    ACTIVE.with(|p| p.as_mut().unwrap().rows.push(row));
}

pub(super) fn run(r: &Registry) {
    let requested = samples::count(r);
    let model = r.require::<Arc<dyn ModelIo>>();
    let contexts = r.require::<Arc<dyn Contexts>>();
    let env = r.require::<Arc<dyn Environments>>().create().unwrap();
    let (caller, _) = super::caller(r, &env, SegmentKind::System);
    let expected: Arc<String> = Arc::new((0..TOKENS).map(|i| format!("{i:08x}")).collect());
    let mut rows = Vec::new();
    let mut requests = 0;
    let window = super::devices::Window::start(r);
    while rows.len() < requested {
        let context = contexts.create(SegmentKind::User).unwrap();
        contexts
            .append(&context, Part::Text("emit the ordered sequence".into()))
            .unwrap();
        contexts.seal(&context, SegmentKind::Model).unwrap();
        ACTIVE.with(|p| {
            *p = Some(Probe {
                contexts: contexts.clone(),
                context: context.clone(),
                expected: expected.clone(),
                due: 0,
                pending: None,
                rows: Vec::new(),
            })
        });
        let id = model
            .submit(Request {
                caller: caller.clone(),
                context: contexts.view(&context, &[0]).unwrap(),
                model: r
                    .require::<Arc<dyn BootConfig>>()
                    .get("MODEL_NAME")
                    .unwrap()
                    .into(),
                tools: vec![],
                parameters: vec![],
            })
            .unwrap();
        let result = loop {
            if let Some(outcome) = model.take_result(&caller, &id) {
                break outcome.unwrap();
            }
            carriers::yield_to_ready();
        };
        assert_eq!(result.len(), TOKENS + 1);
        assert!(matches!(result.last(), Some(Chunk::Finished(_))));
        for (i, chunk) in result[..TOKENS].iter().enumerate() {
            assert!(matches!(chunk, Chunk::Text(t) if t == &expected[i * WIDTH..(i + 1) * WIDTH]));
        }
        let mut probe = ACTIVE.with(Option::take).unwrap();
        assert_eq!(probe.due, TOKENS);
        assert!(probe.pending.is_none() && !probe.rows.is_empty());
        rows.append(&mut probe.rows);
        requests += 1;
    }
    r.require::<Arc<dyn SerialDevice>>()
        .write(
            format!(
                "m8 append-output requests={requests} appends={}\n",
                rows.len()
            )
            .as_bytes(),
        )
        .unwrap();
    let [swap, scratch] = window.end(r, "append-output");
    let waits = swap.waits + scratch.waits;
    let mut frame = samples::Frame::new(r, 5, rows.len());
    for row in rows {
        frame.push(0, row.cpu, row.missing as u64);
        frame.push(1, row.cpu, u64::from(row.unordered));
        if waits == 0 {
            frame.push(2, row.cpu, waits);
        }
        frame.push(3, row.cpu, u64::from(row.changed_carrier));
        frame.push(4, row.cpu, row.ns);
    }
    if waits == 0 {
        frame.finish();
    } else {
        frame.finish_missing(&[2]);
    }
}
