//! Lower synchronous loop regions to register code. The front end, name
//! resolution, module loader, files and exception boundary are the VM's.
//! Linking finishes before the first instruction. A running region is never
//! restarted in the tree evaluator.
use super::*;
mod store;
use store::*;
mod bridge;
mod lower;
mod machine;
mod reuse;
mod rows;

type Reg = u16;
#[derive(Clone, Copy)]
enum Math {
    Add,
    Sub,
    Mul,
    Floor,
    Rem,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Has,
    Missing,
    Is,
    IsNot,
}
#[derive(Clone, Copy)]
enum Native {
    Len,
    List,
    Tuple,
    TupleKey,
    Set,
    Queue,
    Range,
    Abs,
    Sorted,
    PushHeap,
    PopHeap,
    Print,
    Open,
    Exit,
    Sha256,
}
#[derive(Clone, Copy)]
enum Call {
    Function(u16),
    Construct(u16),
    Method(u16),
    Library(Native),
}
#[derive(Clone, Copy)]
enum Op {
    Literal(Reg, W),
    Global(Reg, u16),
    Root(Reg, Reg),
    Save(u16, Reg),
    Copy(Reg, Reg),
    Build(Reg, u8, Reg, u16),
    Pair(Reg, Reg, Reg),
    Append(Reg, Reg),
    Unpack(Reg, Reg, u16),
    Field(Reg, Reg, u16),
    PutField(Reg, u16, Reg),
    Get(Reg, Reg, Reg),
    CopyRows(Reg, Reg, u32),
    Detach(Reg, Reg, Reg),
    CellRead(Reg, Reg, Reg, Reg, bool),
    CompareCell(Reg, Math, Reg, Reg),
    CellPut(Reg, Reg, Reg, Reg),
    Put(Reg, Reg, Reg),
    Inside(Reg, Reg, Reg, Reg),
    Slice(Reg, Reg),
    Neg(Reg, Reg),
    Not(Reg, Reg),
    Binary(Reg, Math, Reg, Reg),
    Iterate(Reg, Reg),
    Jump(u32),
    Branch(Reg, bool, u32),
    // First test exits on exhaustion, the latch branches on a value.
    Next(Reg, Reg, Reg, Reg, bool, u32),
    Invoke(Reg, Call, Reg, u16),
    Direct(Reg, u16, [Reg; 4], u8, bool),
    New(Reg, u16, Reg),
    Method1(Reg, u16, Reg, Reg, bool),
    BranchNil(Reg, bool, u32),
    BranchHas(Reg, Reg, bool, u32, Option<bool>),
    Return(Reg),
    Close(Reg),
    Format(Reg, Reg, u16),
}
#[derive(Default)]
struct Code {
    reducer: bool,
    projection: Option<rows::Plan>,
    template: Vec<W>,
    init: Vec<(Reg, u16)>,
    ops: Vec<Op>,
    size: usize,
    defaults: Vec<Option<W>>,
}
struct ClassInfo {
    source: usize,
    fields: Vec<u16>,
    methods: BTreeMap<u16, u16>,
}
#[derive(Default)]
struct Program {
    code: Vec<Code>,
    classes: Vec<ClassInfo>,
    symbols: Vec<String>,
    constructor: u16,
    less: u16,
}
#[derive(Default)]
struct Machine {
    heap: Store,
    program: Program,
    regs: Vec<W>,
    // Values that cross the VM boundary keep their original identities.
    incoming: BTreeMap<usize, usize>,
    save: BTreeMap<usize, (usize, String)>,
}
impl Vm<'_> {
    pub(super) fn region(&mut self, body: &[Stmt], terminal: bool) -> Option<R<Flow>> {
        if self.deadline.is_none() || self.interrupted || !matches!(self.echo, Echo::Off) {
            return None;
        }
        // One-shot statements, interactive cells and simple loops stay in
        // their normal frames. Linking pays off for nested iteration.
        if !body
            .iter()
            .any(|s| matches!(s,Stmt::While(_,b,_) if b.iter().any(|s|matches!(s,Stmt::For(..)))))
        {
            return None;
        }
        let mut machine = Machine::default();
        let linked = machine.lower(self, body)?;
        // The interpreter cannot claim full source-level visibility into
        // register code. Keep the actual fast path and reject partial traces.
        if linked.is_ok() {
            self.audit_gap("compact")
        }
        Some(linked.and_then(|_| machine.execute(self, terminal)))
    }
}
