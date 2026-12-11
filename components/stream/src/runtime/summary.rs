use super::{Code, FinalFrame, Position, Run};
use crate::{Expected, Offset, Op, VerifiedFragment, WordOp};
use alloc::{format, string::String, sync::Arc, vec::Vec};
use core::fmt::Write;
use iface_environment::Access;
use iface_object::{ContentHash, ObjectId};
use serde_json::json;

fn location(id: &ObjectId, run: &Run) -> String {
    frame_location(
        id,
        &run.flow,
        &run.environment,
        run.cursor.fragment,
        run.cursor.frame.words,
    )
}

fn frame_location(
    id: &ObjectId,
    flow: &ObjectId,
    environment: &ObjectId,
    fragment: ContentHash,
    [r8, r9, r10, r11, r12, r13, r14, r15]: [u64; 8],
) -> String {
    format!(
        "Program stream {}, activity {}, environment {}, fragment {}. Boundary frame r8={r8}, r9={r9}, r10={r10}, r11={r11}, r12={r12}, r13={r13}, r14={r14}, r15={r15}. ",
        flow,
        id,
        environment,
        fragment
    )
}

const ENDED: &str = "Activity has ended.";

pub(super) fn without_frame(activity: &iface_activity::Activity) -> String {
    let id = &activity.id;
    if matches!(activity.state, iface_activity::State::Ended(_)) {
        return format!("Activity {id} has no published program stream frames (0 frames). {ENDED}");
    }
    match &activity.resume {
        iface_activity::ResumeState::Stream { instruction, .. } => {
            format!("The program stream of activity {id} has not run yet (0 frames), will continue from instruction {instruction}.")
        }
        _ => format!("Activity {id} has no published program stream frames (0 frames)."),
    }
}

pub(super) fn ended(id: &ObjectId, result: &FinalFrame) -> String {
    let mut text = frame_location(
        id,
        &result.flow,
        &result.environment,
        result.fragment,
        result.frame.words,
    );
    text.push_str(ENDED);
    text
}
fn instruction(proof: &VerifiedFragment, pc: u32) -> String {
    if let Some(i) = proof.instructions().get(pc as usize)
        && let Some(line) = proof.text.lines().nth(i.line - 1)
    {
        return format!("Instruction {pc} (Line {}, {})", i.line, line.trim());
    }
    format!("Instruction {pc}")
}

pub(super) fn binding(
    id: &ObjectId,
    run: &Run,
    proof: &VerifiedFragment,
    name: &str,
    access: &Access,
) -> String {
    let env = &run.environment;
    let site = instruction(proof, run.cursor.pc);
    let mut text = format!("Environment missing. {}", location(id, run));
    match access {
        Access::Call(args) => {
            let expected = proof
                .names()
                .iter()
                .find(|n| n.name == name)
                .and_then(|n| match &n.expected {
                    Expected::Interface(types) => Some(types),
                    _ => None,
                })
                .expect("verified interface call");
            let params: Vec<_> = expected
                .parameters
                .iter()
                .enumerate()
                .map(|(i, ty)| json!({"name":format!("arg{i}"),"kind":ty}))
                .collect();
            let signature = json!({"parameters":params,"returns":expected.returns});
            write!(text,"{site} requires open interface {name:?}, call parameters {args:?}, signature {signature}. Use stream.submit({env}, implementation fragment text) to get the entry point, stream.create(entry point, {env}) to get the implementation stream. Use env.bind({env}, {name:?}, target JSON text) to fill in, target is {{\"kind\":\"stream\",\"flow\": implementation stream ID,\"entry\": entry byte array,\"environment\":\"{env}\",\"signature\":{signature}}}.").unwrap();
        }
        Access::Memory {
            offset,
            length,
            write,
        } => {
            let direction = if *write { "write" } else { "read" };
            write!(
                text,
                "{site} needs open region {name:?} to {direction} {length} bytes at offset {offset}. "
            )
            .unwrap();
            if let Some(end) = offset.checked_add(*length) {
                write!(text,"Use env.bind({env}, {name:?}, '{{\"kind\":\"new_region\",\"length\":{end}}}') or bind an existing object covering [{offset}, {end}).").unwrap();
            } else {
                write!(
                    text,
                    "Offset plus width exceeds u64, need to fix access position. Use stream.end({}) to end this activity.",
                    id
                )
                .unwrap();
            }
        }
        Access::OpenPath(path) => write!(
            text,
            "{site} needs path {path:?}. Fill with env.bind({env}, {name:?}, target JSON text)."
        )
        .unwrap(),
    }
    let kind = if matches!(access, Access::Call(_)) {
        "interface"
    } else {
        "region"
    };
    write!(
        text,
        "If the name has been deleted, first use env.declare({env}, {name:?}, {kind:?}, \"\") to restore the slot. Retry the original command after filling it in."
    )
    .unwrap();
    text
}

pub(super) fn describe(id: &ObjectId, run: &Run, lookup: impl Fn(ContentHash) -> Option<Arc<Code>>) -> String {
    if let Position::Binding(wait) = &run.position {
        return wait.summary.clone();
    }
    let mut text = location(id, run);
    let activity = id;
    let env = &run.environment;
    match &run.position {
        Position::Edge { edge, selected, .. } => {
            if *selected == iface_stream::Target::Open {
                text.push_str("Code missing. ");
                if let Some(code) = lookup(run.cursor.fragment) {
                    write!(text, "{} transferred to ", instruction(&code.proof, run.cursor.pc)).unwrap();
                }
            }
            let source = lookup(edge.fragment);
            let name = source.as_ref()
                .and_then(|c| c.proof.exits().get(edge.number as usize))
                .map_or("?", String::as_str);
            write!(
                text,
                "Fragment {}'s exit {} ({name}): ",
                edge.fragment,
                edge.number
            )
            .unwrap();
            if *selected == iface_stream::Target::Open {
                let flow = &run.flow;
                let bytes = edge.fragment.0;
                let number = edge.number;
                write!(text,"Open. If this should end, use stream.edit({flow}, {bytes:?}, {number}, \"disconnect\", [1]) to complete this activity; independent fragments can also end with ret. If it should continue, use stream.submit({env}, continuation text) to get the target, then stream.edit({flow}, {bytes:?}, {number}, \"append\", target hash).").unwrap();
            } else {
                text.push_str("There is an existing target.");
            }
        }
        Position::Fault { message, retry } => {
            let pc = run.cursor.pc;
            if let Some(c) = lookup(run.cursor.fragment) {
                write!(text, "{} paused: {message}. ", instruction(&c.proof, pc)).unwrap();
                match c.proof.instructions().get(pc as usize).map(|i| &i.op) {
                    Some(Op::Word(WordOp::Div, _, divisor)) => {
                        write!(text, "Change the divisor r{} to a non-zero value.", 8 + divisor.index()).unwrap()
                    }
                    Some(Op::WordImmediate(WordOp::Div, _, 0)) => {
                        text.push_str("Change the immediate number divisor in the fragment to a non-zero value.");
                    }
                    Some(Op::Memory { site, .. }) => {
                        let m = &c.proof.memory()[*site];
                        let offset = match m.offset {
                            Offset::Constant(n) => n,
                            Offset::Register(r) => run.cursor.frame.words[r.index()],
                        };
                        write!(
                            text,
                            "Region {:?}, offset {offset}, access width {} bytes. ",
                            c.proof.names()[m.name].name,
                            m.width
                        )
                        .unwrap();
                        if m.atomic {
                            text.push_str("The atomic effective address must be aligned to 8 bytes.");
                        }
                    }
                    _ => {}
                }
            } else {
                write!(text, "Instruction {pc} paused: {message}. ").unwrap();
            }
            if *retry {
                write!(text,"Use stream.frame.read({activity}) to read a frame, stream.frame.write({activity}, corrected 192-byte frame) to modify the register, then stream.repair({activity}) to retry.").unwrap();
            }
            write!(text,"Use stream.submit({env}, corrected text) and stream.repair.at({activity}, new hash) to replace instructions.").unwrap();
        }
        Position::Reply { request, .. } => write!(
            text,
            "Instruction {} is waiting for the response of interface request {}.",
            run.cursor.pc,
            request
        )
        .unwrap(),
        Position::Native => write!(text, "Continue from instruction {}.", run.cursor.pc).unwrap(),
        Position::Ended => text.push_str(ENDED),
        Position::Binding(_) => unreachable!(),
    }
    text
}
