use alloc::{format, string::String, vec::Vec};
use core::fmt;
use iface_environment::{Signature, Slot, TargetKind, ValueType};
use iface_object::ContentHash;
use iface_stream::Fragment;
use sha2::{Digest, Sha256};

pub(crate) const FALLTHROUGH_REASON: &str =
    "片段末尾会落出代码，请使用 exit、call.edge、ret 或 jmp";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnostic {
    pub line: usize,
    pub column: usize,
    pub reason: String,
}

impl Diagnostic {
    pub(crate) fn new(line: usize, reason: impl Into<String>) -> Self {
        Self {
            line,
            column: 1,
            reason: reason.into(),
        }
    }

    /// Identify even rejected source by the same digest used for accepted fragments.
    pub(crate) fn report(&self, source: &str, repair: &str) -> String {
        let hash = Sha256::digest(source.as_bytes());
        let line = source.lines().nth(self.line - 1).unwrap_or("").trim();
        format!("片段 {hash:x}，{self}。源码「{line}」。修复：{repair}")
    }

    pub(crate) fn submission(&self, source: &str) -> String {
        if self.reason == FALLTHROUGH_REASON {
            return self.report(source, "最后一条指令之后须明确转移控制。若此处完成独立活动或返回接口结果，在下一行写 ret。需要接续时用已声明并连接的出口。");
        }
        let statement = source.lines().nth(self.line - 1).unwrap_or("").trim_start();
        let op = statement.split_whitespace().next().unwrap_or("");
        let repair = match op {
            "mov" | "movb" | "movsd" | "movdqu" | "xadd" | "xchg" | "cmpxchg" => {
                "按 stream.isa 的操作数组合修改；访存写作 [区域名+字节偏移]，使偏移加宽度不超过绑定长度。"
            }
            "add" | "sub" | "imul" | "div" | "xor" | "and" | "or" | "cmp" |
            "test" | "shl" | "shr" | "sar" => {
                "目的操作数用通用寄存器，源操作数用通用寄存器或整数常量。"
            }
            "je" | "jne" | "jb" | "jae" | "jl" | "jge" => {
                "使用本片段已定义的标签。先 cmp 或 test，再紧接条件跳转，中间不要插标签。"
            }
            "jmp" => "使用本片段已定义的标签作为跳转目标。",
            ".interface" | "call" => {
                "用 env.resolve 核对签名，在标签前声明 .interface 名 (类型列表) -> (类型列表)，call 的两组寄存器与声明逐项匹配。"
            }
            ".exit" | "exit" | "call.edge" => {
                "在标签前用 .exit 名 声明每个用到的出口；exit 和 call.edge 按名字引用它们。"
            }
            _ => {
                "按 stream.isa 核对指令名、操作数和标点，保留一个 .entry 和同名入口标签，改好后重新 stream.submit。"
            }
        };
        self.report(source, repair)
    }

    /// Semantic diagnostics point to the beginning of the offending statement.
    pub(crate) fn in_source(mut self, source: &str) -> Self {
        if self.column == 1
            && let Some(line) = source.lines().nth(self.line - 1)
        {
            self.column += line.chars().take_while(|c| c.is_whitespace()).count();
        }
        self
    }
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "第 {} 行第 {} 列，{}",
            self.line, self.column, self.reason
        )
    }
}

/// Index in the boundary frame. The physical encodings are r8..r15 and xmm0..7.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gpr(pub(crate) u8);

impl Gpr {
    pub fn index(self) -> usize {
        usize::from(self.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Xmm(pub(crate) u8);

impl Xmm {
    pub fn index(self) -> usize {
        usize::from(self.0)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CallTypes {
    pub parameters: Vec<ValueType>,
    pub returns: Vec<ValueType>,
}

impl CallTypes {
    pub fn matches(&self, signature: &Signature) -> bool {
        self.parameters
            .iter()
            .copied()
            .eq(signature.parameters.iter().map(|p| p.kind))
            && self.returns == signature.returns
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Expected {
    Region,
    Interface(CallTypes),
}

impl Expected {
    pub fn kind(&self) -> TargetKind {
        match self {
            Self::Region => TargetKind::Region,
            Self::Interface(_) => TargetKind::Interface,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BindingState {
    Open(Option<Slot>),
    Region { slot: Slot, length: u64 },
    Interface(Slot),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NameUse {
    pub name: String,
    pub line: usize,
    pub expected: Expected,
    pub state: BindingState,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Offset {
    Constant(u64),
    Register(Gpr),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BoundsCheck {
    /// The range was proved against the submitted snapshot.
    Proven,
    /// Check the constant subrange when the open binding is filled.
    AtBinding,
    /// Compare the register offset against the pinned length on every access.
    AtAccess,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MemorySite {
    pub pc: u32,
    /// Fragment-local name index. Environment slot numbers may vary across runs.
    pub name: usize,
    pub offset: Offset,
    pub width: u8,
    pub write: bool,
    pub atomic: bool,
    pub bounds: BoundsCheck,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WordOp {
    Move,
    Add,
    Sub,
    Mul,
    And,
    Or,
    Xor,
    Div,
    Compare,
    Test,
    ShiftLeft,
    ShiftRight,
    ShiftArithmetic,
}

/// Arithmetic on integer offsets. No region or native pointer is resolved by LEA.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EffectiveAddress {
    pub base: Gpr,
    pub index: Option<(Gpr, u8)>,
    pub displacement: i32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VectorOp {
    Move,
    AddScalar,
    SubScalar,
    MulScalar,
    AddLanes,
    Xor,
    DivScalar,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MemoryOp {
    LoadByte(Gpr),
    StoreByte(Gpr),
    Load(Gpr),
    Store(Gpr),
    LoadScalar(Xmm),
    StoreScalar(Xmm),
    LoadVector(Xmm),
    StoreVector(Xmm),
    AtomicAdd(Gpr),
    AtomicSwap(Gpr),
    AtomicCompareExchange { expected: Gpr, replacement: Gpr },
}

impl MemoryOp {
    pub fn width(self) -> u8 {
        match self {
            Self::LoadByte(_) | Self::StoreByte(_) => 1,
            Self::LoadVector(_) | Self::StoreVector(_) => 16,
            _ => 8,
        }
    }
    pub fn writes(self) -> bool {
        matches!(
            self,
            Self::StoreByte(_)
                | Self::Store(_)
                | Self::StoreScalar(_)
                | Self::StoreVector(_)
                | Self::AtomicAdd(_)
                | Self::AtomicSwap(_)
                | Self::AtomicCompareExchange { .. }
        )
    }
    pub(crate) fn exchanges_offset(self, offset: Offset) -> bool {
        matches!((self, offset), (Self::AtomicAdd(r) | Self::AtomicSwap(r) | Self::AtomicCompareExchange { expected: r, .. }, Offset::Register(o)) if r == o)
    }

    pub fn atomic(self) -> bool {
        matches!(self, Self::AtomicAdd(_) | Self::AtomicSwap(_) | Self::AtomicCompareExchange { .. })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Condition {
    Equal,
    NotEqual,
    Below,
    AboveEqual,
    Less,
    GreaterEqual,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Op {
    Immediate(Gpr, u64),
    Word(WordOp, Gpr, Gpr),
    WordImmediate(WordOp, Gpr, u64),
    Lea(Gpr, EffectiveAddress),
    Vector(VectorOp, Xmm, Xmm),
    Memory {
        op: MemoryOp,
        site: usize,
    },
    Jump {
        condition: Option<Condition>,
        target: u32,
    },
    Exit(u32),
    CallEdge {
        target: u32,
        continuation: u32,
    },
    Return,
    Call {
        name: usize,
        arguments: Vec<Gpr>,
        results: Vec<Gpr>,
    },
}

impl Op {
    pub(crate) fn transfers(&self) -> bool {
        matches!(self, Self::Exit(_) | Self::CallEdge { .. } | Self::Return)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Instruction {
    pub line: usize,
    pub op: Op,
}

/// Only verification constructs this object. The translator gets immutable slices.
#[derive(Debug)]
pub struct VerifiedFragment {
    pub(crate) text: String,
    pub(crate) hash: ContentHash,
    pub(crate) entry: String,
    pub(crate) exits: Vec<String>,
    pub(crate) code: Vec<Instruction>,
    pub(crate) names: Vec<NameUse>,
    pub(crate) memory: Vec<MemorySite>,
    pub(crate) checkpoints: Vec<u32>,
}

impl VerifiedFragment {
    pub fn hash(&self) -> ContentHash {
        self.hash
    }
    pub fn entry(&self) -> &str {
        &self.entry
    }
    pub fn exits(&self) -> &[String] {
        &self.exits
    }
    pub fn instructions(&self) -> &[Instruction] {
        &self.code
    }
    pub fn names(&self) -> &[NameUse] {
        &self.names
    }
    pub fn memory(&self) -> &[MemorySite] {
        &self.memory
    }
    pub fn checkpoints(&self) -> &[u32] {
        &self.checkpoints
    }

    pub fn fragment(&self) -> Fragment {
        Fragment {
            hash: self.hash,
            text: self.text.clone(),
            exits: (0..self.exits.len() as u32).collect(),
        }
    }
}
