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
        "流 {}，活动 {}，环境 {}，片段 {}。边界帧 r8={r8}, r9={r9}, r10={r10}, r11={r11}, r12={r12}, r13={r13}, r14={r14}, r15={r15}。",
        flow,
        id,
        environment,
        fragment
    )
}

const ENDED: &str = "活动已结束。";

pub(super) fn without_frame(activity: &iface_activity::Activity) -> String {
    let id = &activity.id;
    if matches!(activity.state, iface_activity::State::Ended(_)) {
        return format!("活动 {id} 没有已发布的程序流帧（0 帧）。{ENDED}");
    }
    match &activity.resume {
        iface_activity::ResumeState::Stream { instruction, .. } => {
            format!("活动 {id} 的程序流尚未运行（0 帧），将从指令 {instruction} 继续。")
        }
        _ => format!("活动 {id} 没有已发布的程序流帧（0 帧）。"),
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
        return format!("指令 {pc}（第 {} 行，{}）", i.line, line.trim());
    }
    format!("指令 {pc}")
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
    let mut text = format!("环境缺失。{}", location(id, run));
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
            write!(text,"{site} 需要开放接口 {name:?}，调用参数 {args:?}，签名 {signature}。用 stream.submit({env}, 实现片段文本) 取得入口，stream.create(入口, {env}) 取得实现流。用 env.bind({env}, {name:?}, 目标 JSON 文本) 填补，目标为 {{\"kind\":\"stream\",\"flow\":实现流ID,\"entry\":入口字节数组,\"environment\":\"{env}\",\"signature\":{signature}}}。").unwrap();
        }
        Access::Memory {
            offset,
            length,
            write,
        } => {
            let direction = if *write { "写入" } else { "读取" };
            write!(
                text,
                "{site} 需要开放区域 {name:?}，从字节偏移 {offset} {direction} {length} 字节。"
            )
            .unwrap();
            if let Some(end) = offset.checked_add(*length) {
                write!(text,"可用 env.bind({env}, {name:?}, '{{\"kind\":\"new_region\",\"length\":{end}}}') 填补，或绑定覆盖 [{offset}, {end}) 的已有对象。").unwrap();
            } else {
                write!(
                    text,
                    "偏移加宽度超过 u64，需修正访问位置。可用 stream.end({}) 结束此活动。",
                    id
                )
                .unwrap();
            }
        }
        Access::OpenPath(path) => write!(
            text,
            "{site} 需要路径 {path:?}。用 env.bind({env}, {name:?}, 目标 JSON 文本) 填补。"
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
        "若名字已删除，先用 env.declare({env}, {name:?}, {kind:?}, \"\") 恢复槽。填补后重试原指令。"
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
                text.push_str("代码缺失。");
                if let Some(code) = lookup(run.cursor.fragment) {
                    write!(text, "{} 转移到", instruction(&code.proof, run.cursor.pc)).unwrap();
                }
            }
            let source = lookup(edge.fragment);
            let name = source.as_ref()
                .and_then(|c| c.proof.exits().get(edge.number as usize))
                .map_or("?", String::as_str);
            write!(
                text,
                "片段 {} 的出口 {}（{name}）",
                edge.fragment,
                edge.number
            )
            .unwrap();
            if *selected == iface_stream::Target::Open {
                let flow = &run.flow;
                let bytes = edge.fragment.0;
                let number = edge.number;
                write!(text,"开放。若此处应结束，用 stream.edit({flow}, {bytes:?}, {number}, \"disconnect\", [1]) 完成本次活动；独立片段也可改以 ret 结束。若应继续，用 stream.submit({env}, 接续文本) 取得目标，再 stream.edit({flow}, {bytes:?}, {number}, \"append\", 目标哈希)。").unwrap();
            } else {
                text.push_str("已有目标。");
            }
        }
        Position::Fault { message, retry } => {
            let pc = run.cursor.pc;
            if let Some(c) = lookup(run.cursor.fragment) {
                write!(text, "{} 暂停，{message}。", instruction(&c.proof, pc)).unwrap();
                match c.proof.instructions().get(pc as usize).map(|i| &i.op) {
                    Some(Op::Word(WordOp::Div, _, divisor)) => {
                        write!(text, "将除数 r{} 改为非零值。", 8 + divisor.index()).unwrap()
                    }
                    Some(Op::WordImmediate(WordOp::Div, _, 0)) => {
                        text.push_str("将片段中的立即数除数改为非零值。");
                    }
                    Some(Op::Memory { site, .. }) => {
                        let m = &c.proof.memory()[*site];
                        let offset = match m.offset {
                            Offset::Constant(n) => n,
                            Offset::Register(r) => run.cursor.frame.words[r.index()],
                        };
                        write!(
                            text,
                            "区域 {:?}，偏移 {offset}，访问宽度 {} 字节。",
                            c.proof.names()[m.name].name,
                            m.width
                        )
                        .unwrap();
                        if m.atomic {
                            text.push_str("原子有效地址须按 8 字节对齐。");
                        }
                    }
                    _ => {}
                }
            } else {
                write!(text, "指令 {pc} 暂停，{message}。").unwrap();
            }
            if *retry {
                write!(text,"用 stream.frame.read({activity}) 取帧，stream.frame.write({activity}, 修正后的192字节帧) 修改寄存器，再 stream.repair({activity}) 重试。").unwrap();
            }
            write!(text,"需替换指令时用 stream.submit({env}, 修正文本) 和 stream.repair.at({activity}, 新哈希)。").unwrap();
        }
        Position::Reply { request, .. } => write!(
            text,
            "指令 {} 等待接口请求 {} 的回复。",
            run.cursor.pc,
            request
        )
        .unwrap(),
        Position::Native => write!(text, "从指令 {} 继续。", run.cursor.pc).unwrap(),
        Position::Ended => text.push_str(ENDED),
        Position::Binding(_) => unreachable!(),
    }
    text
}
