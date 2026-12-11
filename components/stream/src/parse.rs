use crate::ir::*;
use alloc::{collections::BTreeMap, format, string::String, vec, vec::Vec};
use iface_environment::ValueType;
use iface_object::ContentHash;
use sha2::{Digest, Sha256};

type Result<T> = core::result::Result<T, Diagnostic>;

#[derive(Clone, Copy)]
struct Token<'s> {
    text: &'s str,
    column: usize,
}

fn tokens(mut line: &str) -> Vec<Token<'_>> {
    let mut column = 1;
    let mut result = Vec::new();
    while !line.is_empty() {
        let trimmed = line.trim_start();
        column += line[..line.len() - trimmed.len()].chars().count();
        line = trimmed;
        if line.is_empty() {
            break;
        }
        let end = if line.starts_with("->") {
            2
        } else {
            let delimiter = |c: char| c.is_whitespace() || ":[](),+-*".contains(c);
            match line.find(delimiter) {
                Some(0) => 1, // All non-whitespace delimiters are ASCII.
                Some(i) => i,
                None => line.len(),
            }
        };
        result.push(Token {
            text: &line[..end],
            column,
        });
        column += line[..end].chars().count();
        line = &line[end..];
    }
    result
}

pub(crate) fn gpr(s: &str) -> Option<Gpr> {
    Some(Gpr(match s {
        "r8" => 0,
        "r9" => 1,
        "r10" => 2,
        "r11" => 3,
        "r12" => 4,
        "r13" => 5,
        "r14" => 6,
        "r15" => 7,
        _ => return None,
    }))
}

fn xmm(s: &str) -> Option<Xmm> {
    Some(Xmm(match s {
        "xmm0" => 0,
        "xmm1" => 1,
        "xmm2" => 2,
        "xmm3" => 3,
        "xmm4" => 4,
        "xmm5" => 5,
        "xmm6" => 6,
        "xmm7" => 7,
        _ => return None,
    }))
}

pub(crate) fn integer(s: &str) -> Option<u64> {
    if let Some(hex) = s.strip_prefix("0x") {
        hex.bytes()
            .all(|b| b.is_ascii_hexdigit())
            .then(|| u64::from_str_radix(hex, 16).ok())
            .flatten()
    } else {
        s.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| s.parse().ok())
            .flatten()
    }
}

struct Cursor<'t, 's> {
    tokens: &'t [Token<'s>],
    line: usize,
    column: usize,
    end_column: usize,
}

impl<'s> Cursor<'_, 's> {
    fn error(&self, reason: impl Into<String>) -> Diagnostic {
        Diagnostic {
            line: self.line,
            column: self.column,
            reason: reason.into(),
        }
    }

    fn next(&mut self, expected: &str) -> Result<&'s str> {
        let Some((word, tail)) = self.tokens.split_first() else {
            self.column = self.end_column;
            return Err(self.error(format!("The line ends without {expected}")));
        };
        self.column = word.column;
        self.tokens = tail;
        Ok(word.text)
    }

    fn take(&mut self, token: &str) -> bool {
        if self.tokens.first().is_some_and(|word| word.text == token) {
            self.column = self.tokens[0].column;
            self.tokens = &self.tokens[1..];
            return true;
        }
        false
    }

    fn expect(&mut self, token: &str) -> Result<()> {
        let found = self.next(token)?;
        if found != token {
            return Err(self.error(format!("Here needs {token}, read to {found}")));
        }
        Ok(())
    }

    fn finish(&self) -> Result<()> {
        match self.tokens.first() {
            Some(word) => Err(Diagnostic {
                column: word.column,
                ..self.error(format!("Extra operand or token {}", word.text))
            }),
            None => Ok(()),
        }
    }

    fn name(&mut self) -> Result<&'s str> {
        let name = self.next("Name")?;
        let mut chars = name.chars();
        if !chars.next().is_some_and(|c| c == '_' || c.is_alphabetic())
            || !chars.all(|c| c == '_' || c == '.' || c.is_alphanumeric())
        {
            return Err(self.error(format!("Invalid name {name}")));
        }
        Ok(name)
    }

    fn register(&mut self) -> Result<Gpr> {
        let s = self.next("General Register")?;
        gpr(s).ok_or_else(|| self.error(format!("Need r8..r15, read to {s}")))
    }

    fn vector(&mut self) -> Result<Xmm> {
        let s = self.next("Vector Register")?;
        xmm(s).ok_or_else(|| self.error(format!("Need xmm0..xmm7, read to {s}")))
    }

    fn value_type(&mut self) -> Result<ValueType> {
        match self.next("Type")? {
            "u64" => Ok(ValueType::U64),
            "i64" => Ok(ValueType::I64),
            s => Err(self.error(format!("Interface type must be u64 or i64, read {s}"))),
        }
    }

    fn list<T>(&mut self, mut element: impl FnMut(&mut Self) -> Result<T>) -> Result<Vec<T>> {
        self.expect("(")?;
        let mut result = Vec::new();
        if !self.take(")") {
            loop {
                result.push(element(self)?);
                if self.take(")") {
                    break;
                }
                self.expect(",")?;
            }
        }
        Ok(result)
    }

    fn address(&mut self) -> Result<Address<'s>> {
        self.expect("[")?;
        let name = self.name()?;
        if gpr(name).is_some() || xmm(name).is_some() {
            return Err(self.error(format!("The address needs [region + offset], {name} is the register")));
        }
        if self.take("]") {
            return Ok(Address { name, offset: Offset::Constant(0) });
        }
        self.expect("+")?;
        let raw = self.next("Offset")?;
        let offset = gpr(raw)
            .map(Offset::Register)
            .or_else(|| integer(raw).map(Offset::Constant))
            .ok_or_else(|| self.error(format!("Offset must be u64 bytes or r8..r15, read to {raw}")))?;
        self.expect("]")?;
        Ok(Address { name, offset })
    }

    fn operand(&mut self) -> Result<Operand<'s>> {
        if self.tokens.first().is_some_and(|word| word.text == "[") {
            return self.address().map(Operand::Memory);
        }
        if self.take("-") {
            let raw = self.next("Integer")?;
            let value = integer(raw).filter(|&n| n <= 1 << 63)
                .ok_or_else(|| self.error("Negative immediate value out of i64 range"))?;
            return Ok(Operand::Immediate(value.wrapping_neg()));
        }
        let raw = self.next("Operand")?;
        gpr(raw)
            .map(Operand::Word)
            .or_else(|| xmm(raw).map(Operand::Vector))
            .or_else(|| integer(raw).map(Operand::Immediate))
            .ok_or_else(|| self.error(format!("Invalid register or u64 constant {raw}")))
    }

    fn effective_address(&mut self) -> Result<EffectiveAddress> {
        self.expect("[")?;
        let base = self.register()?;
        let mut index = None;
        if self.tokens.first().is_some_and(|t| t.text == "+")
            && self.tokens.get(1).and_then(|t| gpr(t.text)).is_some()
        {
            self.expect("+")?;
            let register = self.register()?;
            let scale = if self.take("*") {
                match self.next("Ratio")? {
                    "1" => 1, "2" => 2, "4" => 4, "8" => 8,
                    _ => return Err(self.error("The lea ratio must be 1, 2, 4, or 8")),
                }
            } else { 1 };
            index = Some((register, scale));
        }
        let mut displacement = 0;
        if !self.take("]") {
            let negative = self.take("-");
            if !negative { self.expect("+")?; }
            let value = integer(self.next("i32 shift")?).ok_or_else(|| self.error("lea requires integer displacement"))?;
            let signed = if negative { -i128::from(value) } else { i128::from(value) };
            displacement = i32::try_from(signed).map_err(|_| self.error("lea displacement exceeds i32 range"))?;
            self.expect("]")?;
        }
        Ok(EffectiveAddress { base, index, displacement })
    }
}

#[derive(Clone, Copy)]
struct Address<'s> {
    name: &'s str,
    offset: Offset,
}

enum Operand<'s> {
    Word(Gpr),
    Vector(Xmm),
    Immediate(u64),
    Memory(Address<'s>),
}

#[derive(Default)]
struct Source<'s> {
    entry: Option<(&'s str, usize)>,
    labels: BTreeMap<&'s str, (u32, usize)>,
    exits: BTreeMap<&'s str, (u32, usize)>,
    exit_names: Vec<String>,
    interfaces: BTreeMap<&'s str, CallTypes>,
    body: Vec<(usize, usize, Vec<Token<'s>>)>,
}

impl<'s> Source<'s> {
    fn collect(text: &'s str) -> Result<Self> {
        let mut source = Self::default();
        let mut in_body = false;
        for (index, line_text) in text.lines().enumerate() {
            let line = index + 1;
            let code = line_text.split('#').next().unwrap_or(line_text);
            let words = tokens(code);
            let Some(&Token {
                text: first,
                column,
            }) = words.first()
            else {
                continue;
            };
            let end_column = code.chars().count() + 1;
            let mut cursor = Cursor {
                tokens: &words,
                line,
                column,
                end_column,
            };
            if first.starts_with('.') {
                if in_body {
                    return Err(cursor.error("Please place the declaration before all tags and instructions"));
                }
                cursor.next("Declaration")?;
                match first {
                    ".entry" => {
                        if source.entry.is_some() {
                            return Err(cursor.error("Duplicate .entry declaration"));
                        }
                        source.entry = Some((cursor.name()?, line));
                    }
                    ".exit" => {
                        let name = cursor.name()?;
                        let n = u32::try_from(source.exit_names.len())
                            .map_err(|_| cursor.error("Export ID exceeds u32"))?;
                        if n == u32::MAX {
                            return Err(cursor.error("Export table is too long"));
                        }
                        if source.exits.insert(name, (n, line)).is_some() {
                            return Err(cursor.error(format!("Duplicate exit {name}")));
                        }
                        source.exit_names.push(name.into());
                    }
                    ".interface" => {
                        let name = cursor.name()?;
                        let parameters = cursor.list(Cursor::value_type)?;
                        cursor.expect("->")?;
                        let returns = cursor.list(Cursor::value_type)?;
                        if source
                            .interfaces
                            .insert(
                                name,
                                CallTypes {
                                    parameters,
                                    returns,
                                },
                            )
                            .is_some()
                        {
                            return Err(cursor.error(format!("Duplicate interface declaration {name}")));
                        }
                    }
                    _ => return Err(cursor.error(format!("Unknown declaration {first}"))),
                }
                cursor.finish()?;
            } else {
                in_body = true;
                let pc =
                    u32::try_from(source.body.len()).map_err(|_| cursor.error("Instruction number exceeds u32"))?;
                if pc == u32::MAX {
                    return Err(cursor.error("Too many fragment instructions"));
                }
                if words.get(1).is_some_and(|word| word.text == ":") {
                    let name = cursor.name()?;
                    cursor.expect(":")?;
                    cursor.finish()?;
                    if source.labels.insert(name, (pc, line)).is_some() {
                        return Err(cursor.error(format!("Duplicate label {name}")));
                    }
                } else {
                    source.body.push((line, end_column, words));
                }
            }
        }
        Ok(source)
    }
}

struct Decoder<'a, 's> {
    source: &'a Source<'s>,
    name_indices: BTreeMap<&'s str, usize>,
    names: Vec<NameUse>,
    sites: Vec<MemorySite>,
    used_exits: Vec<bool>,
}

impl<'s> Decoder<'_, 's> {
    fn name_index(&mut self, name: &'s str, line: usize) -> usize {
        if let Some(&i) = self.name_indices.get(name) {
            return i;
        }
        let i = self.names.len();
        let expected = self
            .source
            .interfaces
            .get(name)
            .cloned()
            .map_or(Expected::Region, Expected::Interface);
        self.names.push(NameUse {
            name: name.into(),
            line,
            expected,
            state: BindingState::Open(None),
        });
        self.name_indices.insert(name, i);
        i
    }

    fn memory(&mut self, pc: u32, line: usize, address: Address<'s>, op: MemoryOp) -> Result<Op> {
        if self.source.interfaces.contains_key(address.name) {
            return Err(Diagnostic::new(
                line,
                format!("Interface {} cannot be used as a memory area", address.name),
            ));
        }
        let name = self.name_index(address.name, line);
        let bounds = match address.offset {
            Offset::Constant(start) => {
                start
                    .checked_add(u64::from(op.width()))
                    .ok_or_else(|| Diagnostic::new(line, "Offset plus access width exceeds u64"))?;
                BoundsCheck::AtBinding
            }
            Offset::Register(_) => BoundsCheck::AtAccess,
        };
        let site = self.sites.len();
        self.sites.push(MemorySite {
            pc,
            name,
            offset: address.offset,
            width: op.width(),
            write: op.writes(),
            atomic: op.atomic(),
            bounds,
        });
        Ok(Op::Memory { op, site })
    }

    fn exit_number(&mut self, cursor: &mut Cursor<'_, 's>) -> Result<u32> {
        let name = cursor.name()?;
        let &(number, _) = self
            .source
            .exits
            .get(name)
            .ok_or_else(|| cursor.error(format!("Exit {name} lacks .exit declaration")))?;
        self.used_exits[number as usize] = true;
        Ok(number)
    }

    fn move_op(&mut self, pc: u32, mnemonic: &str, cursor: &mut Cursor<'_, 's>) -> Result<Op> {
        use Operand::*;
        let dst = cursor.operand()?;
        cursor.expect(",")?;
        let src = cursor.operand()?;
        let line = cursor.line;
        match (mnemonic, dst, src) {
            ("mov", Word(d), Word(s)) => Ok(Op::Word(WordOp::Move, d, s)),
            ("mov", Word(d), Immediate(n)) => Ok(Op::Immediate(d, n)),
            ("mov", Word(d), Memory(a)) => self.memory(pc, line, a, MemoryOp::Load(d)),
            ("mov", Memory(a), Word(s)) => self.memory(pc, line, a, MemoryOp::Store(s)),
            ("movb", Word(d), Memory(a)) => self.memory(pc, line, a, MemoryOp::LoadByte(d)),
            ("movb", Memory(a), Word(s)) => self.memory(pc, line, a, MemoryOp::StoreByte(s)),
            ("movsd", Vector(d), Memory(a)) => self.memory(pc, line, a, MemoryOp::LoadScalar(d)),
            ("movsd", Memory(a), Vector(s)) => self.memory(pc, line, a, MemoryOp::StoreScalar(s)),
            ("movdqu", Vector(d), Vector(s)) => Ok(Op::Vector(VectorOp::Move, d, s)),
            ("movdqu", Vector(d), Memory(a)) => self.memory(pc, line, a, MemoryOp::LoadVector(d)),
            ("movdqu", Memory(a), Vector(s)) => self.memory(pc, line, a, MemoryOp::StoreVector(s)),
            _ => Err(cursor.error(format!("{mnemonic}'s source and destination operand types do not match"))),
        }
    }

    fn call(&mut self, cursor: &mut Cursor<'_, 's>) -> Result<Op> {
        let name = cursor.name()?;
        let types = self
            .source
            .interfaces
            .get(name)
            .ok_or_else(|| cursor.error(format!("Interface {name} lacks .interface declaration")))?;
        let arguments = cursor.list(Cursor::register)?;
        cursor.expect("->")?;
        let results = cursor.list(Cursor::register)?;
        if arguments.len() != types.parameters.len() || results.len() != types.returns.len() {
            return Err(cursor.error(format!(
                "Interface {name} requires {} parameters and {} results, reads {} and {}",
                types.parameters.len(),
                types.returns.len(),
                arguments.len(),
                results.len()
            )));
        }
        for (i, result) in results.iter().enumerate() {
            if results[..i].contains(result) {
                return Err(cursor.error("Result registers must be distinct"));
            }
        }
        Ok(Op::Call {
            name: self.name_index(name, cursor.line),
            arguments,
            results,
        })
    }

    fn instruction(&mut self, pc: u32, cursor: &mut Cursor<'_, 's>) -> Result<Op> {
        let mnemonic = cursor.next("Instruction")?;
        let op = match mnemonic {
            "mov" | "movb" | "movsd" | "movdqu" => self.move_op(pc, mnemonic, cursor)?,
            "lea" => {
                let dst = cursor.register()?;
                cursor.expect(",")?;
                Op::Lea(dst, cursor.effective_address()?)
            }
            "xadd" | "xchg" | "cmpxchg" => {
                let address = cursor.address()?;
                cursor.expect(",")?;
                let r = cursor.register()?;
                let op = if mnemonic == "cmpxchg" {
                    cursor.expect(",")?;
                    MemoryOp::AtomicCompareExchange { expected: r, replacement: cursor.register()? }
                } else if mnemonic == "xadd" {
                    MemoryOp::AtomicAdd(r)
                } else {
                    MemoryOp::AtomicSwap(r)
                };
                self.memory(pc, cursor.line, address, op)?
            }
            "exit" => Op::Exit(self.exit_number(cursor)?),
            "call.edge" => {
                let target = self.exit_number(cursor)?;
                cursor.expect(",")?;
                Op::CallEdge {
                    target,
                    continuation: self.exit_number(cursor)?,
                }
            }
            "ret" => Op::Return,
            "call" => self.call(cursor)?,
            "jmp" | "je" | "jne" | "jb" | "jae" | "jl" | "jge" => {
                let condition = match mnemonic {
                    "je" => Some(Condition::Equal),
                    "jne" => Some(Condition::NotEqual),
                    "jb" => Some(Condition::Below),
                    "jae" => Some(Condition::AboveEqual),
                    "jl" => Some(Condition::Less),
                    "jge" => Some(Condition::GreaterEqual),
                    _ => None,
                };
                let label = cursor.name()?;
                let &(target, _) = self
                    .source
                    .labels
                    .get(label)
                    .ok_or_else(|| cursor.error(format!("Fragment has no tag {label}")))?;
                Op::Jump { condition, target }
            }
            "addsd" | "subsd" | "mulsd" | "divsd" | "paddq" | "pxor" => {
                let operation = match mnemonic {
                    "addsd" => VectorOp::AddScalar,
                    "subsd" => VectorOp::SubScalar,
                    "mulsd" => VectorOp::MulScalar,
                    "divsd" => VectorOp::DivScalar,
                    "paddq" => VectorOp::AddLanes,
                    _ => VectorOp::Xor,
                };
                let dst = cursor.vector()?;
                cursor.expect(",")?;
                Op::Vector(operation, dst, cursor.vector()?)
            }
            _ => {
                let operation = match mnemonic {
                    "add" => WordOp::Add,
                    "sub" => WordOp::Sub,
                    "imul" => WordOp::Mul,
                    "and" => WordOp::And,
                    "or" => WordOp::Or,
                    "xor" => WordOp::Xor,
                    "div" => WordOp::Div,
                    "cmp" => WordOp::Compare,
                    "test" => WordOp::Test,
                    "shl" | "sal" => WordOp::ShiftLeft,
                    "shr" => WordOp::ShiftRight,
                    "sar" => WordOp::ShiftArithmetic,
                    _ => return Err(cursor.error(format!("Unknown instruction {mnemonic}"))),
                };
                let dst = cursor.register()?;
                cursor.expect(",")?;
                match cursor.operand()? {
                    Operand::Word(src) => Op::Word(operation, dst, src),
                    Operand::Immediate(value) => Op::WordImmediate(operation, dst, value),
                    _ => return Err(cursor.error("The source operand must be a general register or integer constant")),
                }
            }
        };
        cursor.finish()?;
        Ok(op)
    }
}

pub(crate) fn decode(text: &str) -> Result<VerifiedFragment> {
    let source = Source::collect(text)?;
    let (entry, entry_line) = source
        .entry
        .ok_or_else(|| Diagnostic::new(1, "Missing .entry tag declaration"))?;
    if source.labels.get(entry).map(|label| label.0) != Some(0) || source.body.is_empty() {
        return Err(Diagnostic::new(
            entry_line,
            format!("Entry {entry} must be marked with the first instruction"),
        ));
    }
    let mut labelled = vec![false; source.body.len()];
    for (name, &(pc, line)) in &source.labels {
        let Some(mark) = labelled.get_mut(pc as usize) else {
            return Err(Diagnostic::new(line, format!("Label {name} is missing instruction")));
        };
        *mark = true;
    }
    let mut decoder = Decoder {
        source: &source,
        name_indices: BTreeMap::new(),
        names: Vec::new(),
        sites: Vec::new(),
        used_exits: vec![false; source.exits.len()],
    };
    let mut code: Vec<Instruction> = Vec::with_capacity(source.body.len());
    let mut checkpoints = Vec::new();
    for (i, (line, end_column, words)) in source.body.iter().enumerate() {
        let pc = i as u32;
        let op = decoder.instruction(
            pc,
            &mut Cursor {
                tokens: words,
                line: *line,
                column: words[0].column,
                end_column: *end_column,
            },
        )?;
        if let Op::Jump { condition, target } = op {
            if condition.is_some()
                && (labelled[i]
                    || !matches!(
                        code.last().map(|i| &i.op),
                        Some(Op::Word(WordOp::Compare | WordOp::Test, ..)
                            | Op::WordImmediate(WordOp::Compare | WordOp::Test, ..))
                    ))
            {
                return Err(Diagnostic::new(
                    *line,
                    "Conditional jump must follow immediately after cmp or test, there must be no label between the two instructions",
                ));
            }
            if target <= pc {
                checkpoints.push(pc);
            }
        }
        code.push(Instruction { line: *line, op });
    }
    for (name, &(number, line)) in &source.exits {
        if !decoder.used_exits[number as usize] {
            return Err(Diagnostic::new(line, format!("Export {name} has never been referenced")));
        }
    }
    crate::verify::control_flow(&code)?;
    Ok(VerifiedFragment {
        hash: ContentHash(Sha256::digest(text.as_bytes()).into()),
        text: text.into(),
        entry: entry.into(),
        names: decoder.names,
        memory: decoder.sites,
        exits: source.exit_names,
        code,
        checkpoints,
    })
}
