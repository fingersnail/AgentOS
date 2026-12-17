//! Cache the same instruction tree the evaluator consumes. The native VM
//! has its own ABI. A CPython cache cannot be executed by this interpreter.
//! A digest catches accidental damage. Input remains untrusted, including
//! lengths and opcodes, even when the digest matches.
use super::*;
use sha2::{Digest, Sha256};
use syntax::{Block, Clause, Declaration, E, Operand, Stmt};

const MAGIC: &[u8] = b"WAPY\x01\r\n\x1a";
const BAD: &str = "ImportError: invalid native Python cache";
const DEPTH: usize = 48;

#[derive(Default)]
struct Writer {
    bytes: Vec<u8>,
    depth: usize,
}
impl Writer {
    fn put(&mut self, data: &[u8]) -> R<()> {
        limited(self.bytes.len() + data.len(), MAX)?;
        self.bytes.extend_from_slice(data);
        Ok(())
    }
    fn count(&mut self, len: usize) -> R<()> {
        limited(len, MAX)?;
        self.put(&(len as u32).to_le_bytes())
    }
}
struct Reader<'a> {
    bytes: &'a [u8],
    depth: usize,
    left: usize,
}
impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> R<&'a [u8]> {
        let (b, rest) = self.bytes.split_at_checked(n).ok_or(BAD)?;
        self.bytes = rest;
        Ok(b)
    }
    fn count(&mut self) -> R<usize> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().map_err(|_| BAD)?) as usize)
    }
    fn charge(&mut self, n: usize) -> R<()> {
        self.left = self
            .left
            .checked_sub(n)
            .ok_or("MemoryError: Python cache limit")?;
        Ok(())
    }
}
trait Code: Sized {
    fn emit(&self, w: &mut Writer) -> R<()>;
    fn read(r: &mut Reader<'_>) -> R<Self>;
}
impl Code for u8 {
    fn emit(&self, w: &mut Writer) -> R<()> {
        w.put(&[*self])
    }
    fn read(r: &mut Reader<'_>) -> R<Self> {
        Ok(r.take(1)?[0])
    }
}
impl Code for bool {
    fn emit(&self, w: &mut Writer) -> R<()> {
        (*self as u8).emit(w)
    }
    fn read(r: &mut Reader<'_>) -> R<Self> {
        match u8::read(r)? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(BAD.into()),
        }
    }
}
impl Code for char {
    fn emit(&self, w: &mut Writer) -> R<()> {
        w.count(*self as usize)
    }
    fn read(r: &mut Reader<'_>) -> R<Self> {
        match char::from_u32(r.count()? as u32) {
            Some(c @ ('(' | '[' | '{' | 's')) => Ok(c),
            _ => Err(BAD.into()),
        }
    }
}
impl Code for String {
    fn emit(&self, w: &mut Writer) -> R<()> {
        w.count(self.len())?;
        w.put(self.as_bytes())
    }
    fn read(r: &mut Reader<'_>) -> R<Self> {
        let n = r.count()?;
        r.charge(n)?;
        Ok(core::str::from_utf8(r.take(n)?).map_err(|_| BAD)?.into())
    }
}
impl<T: Code> Code for Rc<T> {
    fn emit(&self, w: &mut Writer) -> R<()> {
        self.as_ref().emit(w)
    }
    fn read(r: &mut Reader<'_>) -> R<Self> {
        r.charge(core::mem::size_of::<T>() + 2 * core::mem::size_of::<usize>())?;
        Ok(Rc::new(T::read(r)?))
    }
}
impl<T: Code> Code for Option<T> {
    fn emit(&self, w: &mut Writer) -> R<()> {
        self.is_some().emit(w)?;
        if let Some(x) = self {
            x.emit(w)?
        }
        Ok(())
    }
    fn read(r: &mut Reader<'_>) -> R<Self> {
        bool::read(r)?.then(|| T::read(r)).transpose()
    }
}
fn sequence<T: Code>(items: &[T], w: &mut Writer) -> R<()> {
    limited(items.len(), ITEMS)?;
    w.count(items.len())?;
    for item in items {
        item.emit(w)?
    }
    Ok(())
}
impl<T: Code> Code for Vec<T> {
    fn emit(&self, w: &mut Writer) -> R<()> {
        sequence(self, w)
    }
    fn read(r: &mut Reader<'_>) -> R<Self> {
        let n = r.count()?;
        limited(n, ITEMS.min(r.bytes.len()))?;
        r.charge(n * core::mem::size_of::<T>())?;
        (0..n).map(|_| T::read(r)).collect()
    }
}
impl Code for Block {
    fn emit(&self, w: &mut Writer) -> R<()> {
        sequence(self, w)
    }
    fn read(r: &mut Reader<'_>) -> R<Self> {
        Ok(Vec::read(r)?.into())
    }
}
impl<A: Code, B: Code> Code for (A, B) {
    fn emit(&self, w: &mut Writer) -> R<()> {
        self.0.emit(w)?;
        self.1.emit(w)
    }
    fn read(r: &mut Reader<'_>) -> R<Self> {
        Ok((A::read(r)?, B::read(r)?))
    }
}
impl<A: Code, B: Code, C: Code> Code for (A, B, C) {
    fn emit(&self, w: &mut Writer) -> R<()> {
        self.0.emit(w)?;
        self.1.emit(w)?;
        self.2.emit(w)
    }
    fn read(r: &mut Reader<'_>) -> R<Self> {
        Ok((A::read(r)?, B::read(r)?, C::read(r)?))
    }
}
impl Code for Clause {
    fn emit(&self, w: &mut Writer) -> R<()> {
        self.target.emit(w)?;
        self.iterable.emit(w)?;
        self.filters.emit(w)
    }
    fn read(r: &mut Reader<'_>) -> R<Self> {
        Ok(Self {
            target: Code::read(r)?,
            iterable: Code::read(r)?,
            filters: Code::read(r)?,
        })
    }
}
impl Code for Declaration {
    fn emit(&self, w: &mut Writer) -> R<()> {
        self.generator.emit(w)?;
        self.name.emit(w)?;
        self.deferred.emit(w)?;
        w.count(self.types.len())?;
        for (k, v) in &self.types {
            k.emit(w)?;
            v.emit(w)?
        }
        Ok(())
    }
    fn read(r: &mut Reader<'_>) -> R<Self> {
        // A sourceless cache has no text for inspect.getsource.
        Ok(Self {
            source: None,
            generator: Code::read(r)?,
            name: Code::read(r)?,
            deferred: Code::read(r)?,
            types: Vec::<(String, syntax::Ex)>::read(r)?.into_iter().collect(),
        })
    }
}
macro_rules! number {
    ($ty:ty) => {
        impl Code for $ty {
            fn emit(&self, w: &mut Writer) -> R<()> {
                w.put(&self.to_le_bytes())
            }
            fn read(r: &mut Reader<'_>) -> R<Self> {
                Ok(Self::from_le_bytes(r.take(8)?.try_into().map_err(|_| BAD)?))
            }
        }
    };
}
number!(i64);
number!(f64);

// Define both directions together. Tags belong to the cache ABI, not the
// compiler's in-memory enum representation. No pointers or host-sized values.
macro_rules! instructions {
    ($kind:ty, $($tag:literal => $name:ident $(($($field:ident),+))?),+ $(,)?) => {
        impl Code for $kind {
            fn emit(&self,w:&mut Writer)->R<()>{
                w.depth+=1;
                limited(w.depth,DEPTH)?;
                match self {
                    $(Self::$name $(($($field),+))? => {
                        w.put(&[$tag])?;
                        $($($field.emit(w)?;)+)?
                    })+
                }
                w.depth-=1;
                Ok(())
            }
            fn read(r:&mut Reader<'_>)->R<Self>{
                r.depth+=1;
                limited(r.depth,DEPTH)?;
                let op=match u8::read(r)? {
                    $($tag => Self::$name $(($(instructions!(@read r $field)),+))?,)+
                    _=>return Err(BAD.into()),
                };
                r.depth-=1;
                op.check()?;
                Ok(op)
            }
        }
    };
    (@read $r:ident $field:ident) => {Code::read($r)?};
}
instructions!(Operand,1=>Name(name),2=>Integer(n),3=>Float(x),4=>Expr(expr));
instructions!(E,
    1=>Arithmetic(op,l,r), 2=>Atom(s), 3=>Text(s), 4=>Fmt(items), 5=>Bytes(b),
    6=>Unary(op,x), 7=>Binary(op,l,r), 8=>Choice(c,a,b), 9=>Dot(x,n),
    10=>Index(x,i), 11=>Slice(a,b,c), 12=>Call(f,args), 13=>Collect(k,v),
    14=>Comp(k,x,clauses), 15=>Generator(b), 16=>Lambda(args,x),
);
instructions!(Stmt,
    1=>Eval(e), 2=>Set(v,op,x), 3=>If(c,b,f), 4=>For(v,it,b,f), 5=>While(c,b,f),
    6=>Class(name,b), 7=>Fn(decl,args,b,is_async), 8=>Return(v), 9=>Yield(x),
    10=>Import(m,n,a), 11=>With(p,b,is_async), 12=>Break,13=>Continue,
    14=>Raise(e), 15=>Assert(c,msg), 16=>Try(b,h,e,f), 17=>Scope(s,n),18=>Pass,
);
impl Operand {
    fn check(&self) -> R<()> {
        if matches!(self,Self::Name(n) if n.is_empty()) {
            return Err(BAD.into());
        }
        Ok(())
    }
}
impl E {
    fn check(&self) -> R<()> {
        match self {
            Self::Atom(n) if n.is_empty() => Err(BAD.into()),
            Self::Generator(body) if !matches!(body.first(), Some(Stmt::For(..))) => {
                Err(BAD.into())
            }
            Self::Comp(_, _, clauses) if clauses.is_empty() => Err(BAD.into()),
            _ => Ok(()),
        }
    }
}
impl Stmt {
    fn check(&self) -> R<()> {
        match self {
            Self::Set(vars, op, _) if vars.is_empty() || !op.ends_with('=') => Err(BAD.into()),
            _ => Ok(()),
        }
    }
}

fn target(expr: &E, unpack: bool) -> R<()> {
    match expr {
        E::Atom(n)
            if !matches!(n.as_str(), "True" | "False" | "None" | "__debug__")
                && n.starts_with(|c: char| c == '_' || c.is_alphabetic()) =>
        {
            Ok(())
        }
        E::Dot(..) | E::Index(..) => Ok(()),
        E::Collect('(' | '[', parts) if unpack => {
            for part in parts {
                target(part, true)?
            }
            Ok(())
        }
        _ => Err("SyntaxError: invalid assignment target".into()),
    }
}
fn control(body: &Block, function: bool, in_loop: bool) -> R<()> {
    use Stmt::*;
    for stmt in body.iter() {
        match stmt {
            Set(vars, op, _) => {
                for expr in vars {
                    target(expr, op == "=")?
                }
            }
            Scope(s, _) if s == "nonlocal" && !function => {
                return Err("SyntaxError: nonlocal outside function".into());
            }
            Return(_) | Yield(_) if !function => return Err("SyntaxError: outside function".into()),
            Break | Continue if !in_loop => return Err("SyntaxError: outside loop".into()),
            Class(_, b) => control(b, false, false)?,
            Fn(_, args, b, _) => {
                let mut params = BTreeSet::new();
                for (name, _) in args {
                    if !params.insert(name) {
                        return Err("SyntaxError: duplicate argument".into());
                    }
                }
                control(b, true, false)?
            }
            For(_, _, b, e) | While(_, b, e) => {
                if let For(v, ..) = stmt {
                    target(v, true)?
                }
                control(b, function, true)?;
                control(e, function, in_loop)?
            }
            If(_, b, e) => {
                control(b, function, in_loop)?;
                control(e, function, in_loop)?
            }
            Try(b, h, e, f) => {
                control(b, function, in_loop)?;
                for (_, _, c) in h {
                    control(c, function, in_loop)?
                }
                control(e, function, in_loop)?;
                control(f, function, in_loop)?;
            }
            With(_, b, _) => control(b, function, in_loop)?,
            _ => {}
        }
    }
    Ok(())
}
fn compile(s: &str) -> R<Vec<u8>> {
    let block = syntax::parse_file(s)?;
    let mut w = Writer::default();
    w.put(MAGIC)?;
    w.put(&[0; 32])?;
    block.emit(&mut w)?;
    control(&block, false, false)?;
    let sum = Sha256::digest(&w.bytes[MAGIC.len() + 32..]);
    w.bytes[MAGIC.len()..MAGIC.len() + 32].copy_from_slice(&sum);
    Ok(w.bytes)
}
pub(super) fn load(data: &[u8]) -> R<Block> {
    let body = data.strip_prefix(MAGIC).ok_or(BAD)?;
    let (hash, bytes) = body.split_at_checked(32).ok_or(BAD)?;
    if &Sha256::digest(bytes)[..] != hash {
        return Err(BAD.into());
    }
    let mut r = Reader {
        bytes,
        depth: 0,
        left: MAX * 2,
    };
    let code = Block::read(&mut r)?;
    if !r.bytes.is_empty() {
        return Err(BAD.into());
    }
    control(&code, false, false)?;
    Ok(code)
}
fn operands(args: &[String], stdin: &[u8]) -> R<Option<(bool, Vec<String>)>> {
    let quiet = args
        .first()
        .is_some_and(|a| matches!(a.as_str(), "-q" | "--quiet"));
    let args = &args[usize::from(quiet)..];
    let literal = args.first().is_some_and(|a| a == "--");
    let args = &args[usize::from(literal)..];
    if args.is_empty() || (!literal && args.iter().any(|a| a.starts_with('-') && a != "-")) {
        return Ok(None);
    }
    let mut paths = Vec::new();
    if args == ["-"] {
        limited(stdin.len(), MAX)?;
        for line in core::str::from_utf8(stdin)
            .map_err(|_| "UnicodeError")?
            .lines()
        {
            limited(paths.len() + 1, ITEMS)?;
            paths.push(line.trim_end().into());
        }
    } else {
        limited(args.len(), ITEMS)?;
        paths.extend_from_slice(args);
    }
    Ok(Some((quiet, paths)))
}

fn cache_paths(file: &str) -> R<(String, String)> {
    if file.is_empty() || file.len() > 4096 || file.contains('\0') {
        return Err("ValueError: invalid source path".into());
    }
    let (dir, leaf) = file
        .rsplit_once('/')
        .map_or(("__pycache__".to_string(), file), |(dir, leaf)| {
            (format!("{dir}/__pycache__"), leaf)
        });
    let stem = leaf.rsplit_once('.').map_or(leaf, |(n, _)| n);
    let path = format!("{dir}/{stem}.wagent-1.pyc");
    limited(path.len(), 4096)?;
    Ok((dir, path))
}

/// Sparse workspace hints for an explicit compiler invocation. Includes the
/// cache directory and target so repeated builds see existing metadata.
/// Paths use the command's cwd. A missing cache is a normal first compile.
pub fn py_compile_inputs(argv: &[String], stdin: &[u8]) -> Result<Vec<String>, String> {
    let Some(opts) = python_options(argv) else {
        return Ok(vec![]);
    };
    let [m, name, args @ ..] = &argv[opts.index..] else {
        return Ok(vec![]);
    };
    if opts.literal || m != "-m" || name != "py_compile" {
        return Ok(vec![]);
    }
    let Some((_, files)) = operands(args, stdin)? else {
        return Ok(vec![]);
    };
    let mut result = BTreeSet::new();
    let mut bytes = 0;
    for f in files {
        let (dir, target) = cache_paths(&f)?;
        bytes += f.len() + dir.len() + target.len();
        limited(bytes, MAX)?;
        result.extend([f, dir, target]);
    }
    Ok(result.into_iter().collect())
}

impl Vm<'_> {
    fn compile_file(&mut self, file: &str) -> R<()> {
        self.tick()?;
        let path = self.fs.path(file)?;
        let (folder, cache) = cache_paths(&path)?;
        let mode = self
            .fs
            .files
            .get(&path)
            .map_or(0o600, |(m, _)| m & 0o666 | 0o200);
        let bytes = self.fs.read(&path)?;
        let source = core::str::from_utf8(bytes).map_err(|_| "SyntaxError: source encoding")?;
        let compiled = compile(source.trim_start_matches('\u{feff}'))?;
        self.tick()?;
        self.charge(compiled.len())?;
        self.fs.make_dirs(&folder, 0o755, false, true)?;
        self.fs.write(&cache, &compiled, 0, true)?;
        if self.fs.created.contains(&cache)
            && let Some(f) = self.fs.files.get_mut(&cache)
        {
            f.0 = mode;
        }
        Ok(())
    }
    pub(super) fn py_compile(&mut self, args: &[String]) -> R<i32> {
        let Some((quiet, args)) = operands(args, &self.fs.input)? else {
            push(&mut self.fs.err, b"usage: py_compile [-q] filenames\n")?;
            return Ok(2);
        };
        let mut status = 0;
        for path in &args {
            if let Err(e) = self.compile_file(path) {
                if e.starts_with("KeyboardInterrupt")
                    || e.starts_with("TimeoutError")
                    || e.starts_with("MemoryError")
                {
                    return Err(e);
                }
                status = 1;
                if !quiet {
                    push(&mut self.fs.err, format!("{path}: {e}\n").as_bytes())?
                }
            }
        }
        Ok(status)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn packed(body: &[u8]) -> Vec<u8> {
        let mut data = MAGIC.to_vec();
        data.extend_from_slice(&Sha256::digest(body));
        data.extend_from_slice(body);
        data
    }

    #[test]
    fn malformed_instructions_are_rejected_even_with_matching_digest() {
        for body in [
            &[1, 0, 0, 0, 255][..],           // unknown opcode
            &[0, 0, 0, 0, 18],                // trailing instruction
            &[1, 0, 0, 0, 1, 2, 0, 0, 0, 0],  // empty atom
            &[1, 0, 0, 0, 1, 15, 0, 0, 0, 0], // generator without for
            &[255, 255, 255, 255],            // impossible length
            &[1, 0, 0, 0, 12],                // break at module level
        ] {
            assert!(load(&packed(body)).is_err());
        }
        let mut nested = vec![1, 0, 0, 0, 1];
        for _ in 0..DEPTH + 1 {
            nested.extend_from_slice(&[6, 1, 0, 0, 0, b'-']);
        }
        nested.extend_from_slice(&[2, 1, 0, 0, 0, b'1']);
        assert!(load(&packed(&nested)).is_err());
    }
}
