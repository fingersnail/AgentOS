use super::samples;
use agent_assembly::Registry;
use agent_base::sync::ThreadLock;
use alloc::{format, sync::Arc, vec, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use iface_context::{Contexts, Part, SegmentKind};
use iface_environment::Environments;
use iface_event::Events;
use iface_model::{ConfiguredModel, MODEL_PROGRESS, ModelControl, ModelIo, Request, Chunk};
use iface_platform::{Clock, Locked};
use iface_serial::SerialDevice;

static DECODED: AtomicBool = AtomicBool::new(false);
static APPENDED: AtomicUsize = AtomicUsize::new(0);
static TEXT_STORE_NS: AtomicU64 = AtomicU64::new(0);
struct ParseTimes {
    clock: Arc<dyn Clock>,
    start: u64,
    text: Vec<u64>,
}
static PARSE: ThreadLock<Option<ParseTimes>> = ThreadLock::new(None);

fn mark(kind: &'static str, _: u64, count: u64) {
    match kind {
        "model.parse_event" | "model.parsed_text" => PARSE.with(|slot| {
            let p = slot.as_mut().unwrap();
            let now = p.clock.now_ns();
            if kind == "model.parse_event" {
                p.start = now;
            } else {
                p.text.push(now - p.start);
            }
        }),
        "model.parsed" => DECODED.store(true, Relaxed),
        "model.text_batch" => APPENDED.store(count as usize, Relaxed),
        "call.store_ns" if APPENDED.load(Relaxed) != 0 => {
            // This fixture drives one exchange. Its first storage operation after
            // text_batch is the context append that makes the group visible.
            let _ = TEXT_STORE_NS.compare_exchange(0, count, Relaxed, Relaxed);
        }
        _ => {}
    }
}

pub(super) fn chunks(r: &Registry) {
    let clock = r.require::<Arc<dyn Clock>>();
    let events = r.require::<Arc<dyn Events>>();
    let contexts = r.require::<Arc<dyn Contexts>>();
    let cpu = *r.require::<fn() -> u32>();
    let count = samples::count(r);
    let mut frame = samples::Frame::new(r, 2, count);
    let env = r.require::<Arc<dyn Environments>>().create().unwrap();
    let (caller, context) = super::caller(r, &env, SegmentKind::User);
    contexts
        .append(&context, Part::Text("stream the requested text".into()))
        .unwrap();
    contexts.seal(&context, SegmentKind::Model).unwrap();
    let scheduler = agent_model::manual_driver(r, ThreadLock::new, cpu, mark, true);
    let (model, _) = r
        .require::<ConfiguredModel>()
        .as_ref()
        .expect("configured model");
    let req = Request {
        caller: caller.clone(),
        context: contexts.view(&context, &[0]).unwrap(),
        model: model.clone(),
        parameters: vec![],
        tools: vec![],
    };
    let id = scheduler.submit(req).unwrap();
    let interest = events
        .unobserved_publications_for(
            MODEL_PROGRESS,
            &id,
            &[
                caller.agent.clone(),
                caller.activity.clone(),
                context.clone(),
            ],
        )
        .unwrap();
    let mut fragments_ns = 0;
    let mut largest_batch = 0;
    let mut turns = Vec::new();
    let mut append_shares = Vec::with_capacity(count);
    let mut append_total = 0;
    let mut parsed = Vec::with_capacity(count);
    PARSE.with(|p| {
        *p = Some(ParseTimes {
            clock: clock.clone(),
            start: 0,
            text: Vec::with_capacity(count),
        })
    });
    let result = loop {
        let begin = clock.now_ns();
        let advanced = scheduler.poll().unwrap();
        let elapsed = clock.now_ns() - begin;
        let batch = APPENDED.swap(0, Relaxed);
        if DECODED.swap(false, Relaxed) || batch != 0 {
            fragments_ns += elapsed;
        }
        if batch != 0 {
            // Assign each text event its own JSON parse and split the remaining
            // active poll time exactly, including earlier partial SSE bodies.
            let observed = !interest.is_unobserved();
            PARSE.with(|p| core::mem::swap(&mut parsed, &mut p.as_mut().unwrap().text));
            assert_eq!(parsed.len(), batch);
            let shared = fragments_ns.checked_sub(parsed.iter().sum()).unwrap();
            let n = batch as u64;
            let append = TEXT_STORE_NS.swap(0, Relaxed);
            assert!(append > 0 && append <= shared);
            append_total += append;
            let carrier = cpu();
            for (i, &own) in parsed.iter().enumerate() {
                append_shares.push(append / n + u64::from((i as u64) < append % n));
                frame.push(
                    0,
                    carrier,
                    own + shared / n + u64::from((i as u64) < shared % n),
                );
                frame.push(1, carrier, u64::from(observed));
            }
            turns.push((fragments_ns, append, parsed.clone()));
            parsed.clear();
            fragments_ns = 0;
            largest_batch = largest_batch.max(batch);
        }
        if let Some(result) = scheduler.take_result(&caller, &id) {
            break result.unwrap();
        }
        if !advanced {
            agent_base::carriers::yield_to_ready();
        }
    };
    assert_eq!(result.len(), count + 1);
    assert!(matches!(result.last(), Some(Chunk::Finished(_))));
    assert!(
        result[..count]
            .iter()
            .all(|c| matches!(c, Chunk::Text(t) if t == "x"))
    );
    append_shares.sort_unstable();
    let append_p50 = append_shares[(count - 1) / 2];
    let active_ns = turns.iter().map(|(elapsed, ..)| elapsed).sum::<u64>();
    r.require::<Arc<dyn SerialDevice>>()
        .write(
            format!(
                "m8 model-chunk decode_turns={} largest_batch={largest_batch} active_cpu_ns={active_ns} text_append_ns={append_total} chunk_append_p50_ns={append_p50}\n",
                turns.len()
            )
            .as_bytes(),
        )
        .unwrap();
    PARSE.with(Option::take);
    frame.finish_chunks(&turns);
}
