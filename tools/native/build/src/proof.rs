//! Small proof compiler for the universally quantified nat/equality fragment.
//! The portable object records a derivation, not a trusted result bit. Neither
//! object loading nor checking executes source or trusts a digest as evidence.
use super::*;
const VO: &[u8] = b"AgentOS.NatEq.vo\x01";
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
enum N {
    Zero,
    Var(u8),
    Succ(Box<N>),
    Plus(Box<N>, Box<N>),
}
use N::*;
type Eqn = (N, N);
#[derive(Serialize, Deserialize, Debug)]
enum Rule {
    Induct(u8, String),
    Refl,
    Symmetry,
    Rewrite(String, bool),
    Apply(String),
}
#[derive(Serialize, Deserialize, Debug)]
enum Atom {
    True,
    False,
}
#[derive(Serialize, Deserialize, Debug)]
struct Theorem {
    name: String,
    arity: u8,
    // Preserve the original equation wire representation. Exactly one
    // proposition constructor is admitted by the kernel.
    goal: Option<Eqn>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    atom: Option<Atom>,
    derivation: Vec<Rule>,
}
#[derive(Serialize, Deserialize)]
struct Library {
    arith: bool,
    theorems: Vec<Theorem>,
}
fn succ(x: N) -> N {
    Succ(Box::new(x))
}
fn plus(a: N, b: N) -> N {
    Plus(Box::new(a), Box::new(b))
}
impl N {
    fn valid(&self, arity: u8, depth: u16, budget: &mut usize) -> R<()> {
        check(depth <= 112 && *budget > 0, "term limit")?;
        *budget -= 1;
        match self {
            Var(i) => check(*i < arity, "unbound term"),
            Succ(n) => n.valid(arity, depth + 1, budget),
            Plus(a, b) => {
                a.valid(arity, depth + 1, budget)?;
                b.valid(arity, depth + 1, budget)
            }
            Zero => Ok(()),
        }
    }
    fn subst(&self, i: u8, x: &N) -> N {
        match self {
            Var(k) if i == *k => x.clone(),
            Succ(n) => succ(n.subst(i, x)),
            Plus(a, b) => plus(a.subst(i, x), b.subst(i, x)),
            _ => self.clone(),
        }
    }
    fn norm(&self) -> N {
        fn add(a: N, b: N) -> N {
            match a {
                Zero => b,
                Succ(x) => succ(add(*x, b)),
                _ => plus(a, b),
            }
        }
        match self {
            Succ(n) => succ(n.norm()),
            Plus(a, b) => add(a.norm(), b.norm()),
            _ => self.clone(),
        }
    }
    fn matches(&self, term: &N, args: &mut [Option<N>]) -> bool {
        match (self, term) {
            (Var(i), _) if (*i as usize) < args.len() => {
                let slot = &mut args[*i as usize];
                if let Some(old) = slot {
                    old == term
                } else {
                    *slot = Some(term.clone());
                    true
                }
            }
            (Succ(a), Succ(b)) => a.matches(b, args),
            (Plus(x, y), Plus(a, b)) => x.matches(a, args) && y.matches(b, args),
            _ => self == term,
        }
    }
    fn instance(&self, args: &[Option<N>], limit: &mut usize) -> R<N> {
        check(*limit > 0, "rewrite expansion")?;
        *limit -= 1;
        Ok(match self {
            Var(i) if (*i as usize) < args.len() => {
                let value = args[*i as usize].as_ref().ok_or("ambiguous rewrite")?;
                value.valid(255, 0, limit)?;
                value.clone()
            }
            Succ(n) => succ(n.instance(args, limit)?),
            Plus(a, b) => plus(a.instance(args, limit)?, b.instance(args, limit)?),
            _ => self.clone(),
        })
    }
    // Rewrite a single occurrence by equality elimination. Bound theorem
    // variables are pattern variables; induction hypotheses are rigid.
    fn replace(&mut self, from: &N, to: &N, arity: u8) -> R<bool> {
        let mut args = vec![None; arity as usize];
        if from.matches(self, &mut args) {
            *self = to.instance(&args, &mut 1024)?;
            return Ok(true);
        }
        match self {
            Succ(x) => x.replace(from, to, arity),
            Plus(x, y) => Ok(x.replace(from, to, arity)? || y.replace(from, to, arity)?),
            _ => Ok(false),
        }
    }
}
fn valid((x, y): &Eqn, k: u8) -> R<()> {
    let mut budget = 1024;
    x.valid(k, 0, &mut budget)?;
    y.valid(k, 0, &mut budget)
}
fn normal((x, y): &Eqn) -> Eqn {
    (x.norm(), y.norm())
}
type Env = Map<String, (u8, Eqn)>;
fn verify(t: &Theorem, ctx: &mut Env) -> R<()> {
    check(
        t.arity <= 24 && !ctx.contains_key(&t.name),
        "invalid binder or duplicate theorem",
    )?;
    check(t.atom.is_none(), "ambiguous proposition")?;
    let goal = t.goal.as_ref().ok_or("missing equation")?;
    valid(goal, t.arity)?;
    let mut stack = vec![(normal(goal), Env::new())];
    for rule in &t.derivation {
        let (mut eq, mut locals) = stack.pop().ok_or("no open goal")?;
        match rule {
            Rule::Induct(i, h) => {
                // Do not generalize a goal while retaining hypotheses on a free variable.
                check(
                    *i < t.arity && locals.is_empty() && !h.is_empty(),
                    "invalid induction context",
                )?;
                let at = |x: &N| normal(&(eq.0.subst(*i, x), eq.1.subst(*i, x)));
                let base = at(&Zero);
                let step = at(&succ(Var(*i)));
                valid(&step, t.arity)?;
                locals.insert(h.clone(), (0, eq));
                stack.push((step, locals));
                stack.push((base, Env::new()));
                continue;
            }
            Rule::Refl => {
                check(eq.0 == eq.1, "reflexivity: terms are not convertible")?;
                continue;
            }
            Rule::Symmetry => core::mem::swap(&mut eq.0, &mut eq.1),
            Rule::Apply(name) | Rule::Rewrite(name, _) => {
                let (arity, (a, b)) = locals
                    .get(name)
                    .or_else(|| ctx.get(name))
                    .ok_or_else(|| format!("unknown proof {name}"))?;
                if matches!(rule, Rule::Apply(_)) {
                    let mut args = vec![None; *arity as usize];
                    check(
                        a.matches(&eq.0, &mut args) && b.matches(&eq.1, &mut args),
                        "proof has the wrong type",
                    )?;
                    continue;
                }
                let (from, to) = if matches!(rule, Rule::Rewrite(_, true)) {
                    (b, a)
                } else {
                    (a, b)
                };
                check(
                    eq.0.replace(from, to, *arity)? || eq.1.replace(from, to, *arity)?,
                    "no matching subterm",
                )?;
                valid(&eq, t.arity)?;
                eq = normal(&eq);
            }
        }
        stack.push((eq, locals))
    }
    check(stack.is_empty(), "incomplete proof")?;
    ctx.insert(t.name.clone(), (t.arity, normal(goal)));
    Ok(())
}
fn kernel(lib: &Library) -> R<()> {
    let mut ctx = Env::new();
    // Derive the arithmetic library by the same induction and equality rules.
    // No imported theorem becomes an axiom.
    if lib.arith {
        for (name, arity, goal, rev, alias) in [
            (
                "plus_n_O",
                1,
                (Var(0), plus(Var(0), Zero)),
                true,
                "Nat.add_0_r",
            ),
            (
                "plus_n_Sm",
                2,
                (succ(plus(Var(0), Var(1))), plus(Var(0), succ(Var(1)))),
                true,
                "Nat.add_succ_r",
            ),
        ] {
            verify(
                &Theorem {
                    name: name.into(),
                    arity,
                    goal: Some(goal.clone()),
                    atom: None,
                    derivation: vec![
                        Rule::Induct(0, "ih".into()),
                        Rule::Refl,
                        Rule::Rewrite("ih".into(), rev),
                        Rule::Refl,
                    ],
                },
                &mut ctx,
            )?;
            ctx.insert(alias.into(), (arity, (goal.1, goal.0)));
        }
    }
    check(
        !lib.theorems.is_empty() && lib.theorems.len() <= 64,
        "expected proof",
    )?;
    // Logical constants have no coercion to equations. True has the
    // single constructor I; False has no introduction rule.
    let mut truth = Set::from([String::from("I")]);
    for t in &lib.theorems {
        check(
            !truth.contains(&t.name) && !ctx.contains_key(&t.name),
            "duplicate name",
        )?;
        if let Some(atom) = &t.atom {
            check(
                t.goal.is_none() && t.arity == 0,
                "invalid logical statement",
            )?;
            let [Rule::Apply(name)] = t.derivation.as_slice() else {
                return Err("expected closed term of proposition type".into());
            };
            check(truth.contains(name), "unknown proof of proposition")?;
            check(
                matches!(atom, Atom::True),
                "term has type True but expected False",
            )?;
            truth.insert(t.name.clone());
        } else {
            verify(t, &mut ctx)?
        }
    }
    Ok(())
}
fn tokens(s: &str) -> R<Vec<String>> {
    let mut out = Vec::new();
    let mut i = 0;
    let mut comment = 0;
    let b = s.as_bytes();
    check(
        b.len() <= 32768 && s.is_ascii(),
        "source outside ASCII fragment or too large",
    )?;
    while i < b.len() {
        if b[i..].starts_with(b"(*") {
            comment += 1;
            i += 2;
            continue;
        }
        if comment > 0 && b[i..].starts_with(b"*)") {
            comment -= 1;
            i += 2;
            continue;
        }
        if comment > 0 || b[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        let start = i;
        i += 1;
        if b[start].is_ascii_alphanumeric() || b[start] == b'_' {
            while i < b.len()
                && (b[i].is_ascii_alphanumeric()
                    || b"_'".contains(&b[i])
                    || b[i] == b'.' && b.get(i + 1).is_some_and(u8::is_ascii_alphabetic))
            {
                i += 1
            }
        } else if b[start..].starts_with(b"<-") {
            i += 1
        }
        out.push(s[start..i].to_string());
        check(out.len() < 2048, "token limit")?;
    }
    check(comment == 0, "unclosed comment")?;
    Ok(out)
}
struct Parse {
    t: Vec<String>,
    idx: usize,
    vars: Vec<String>,
}
impl Parse {
    fn eat(&mut self, x: &str) -> bool {
        if self.t.get(self.idx).is_some_and(|s| s == x) {
            self.idx += 1;
            true
        } else {
            false
        }
    }
    fn want(&mut self, x: &str) -> R<()> {
        check(self.eat(x), &format!("expected {x}"))
    }
    fn take(&mut self) -> R<String> {
        let x = self.t.get(self.idx).ok_or("unexpected end")?.clone();
        self.idx += 1;
        Ok(x)
    }
    fn ident(&mut self) -> R<String> {
        let x = self.take()?;
        check(
            x.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_'),
            "expected identifier",
        )?;
        Ok(x)
    }
    fn var(&self, x: &str) -> R<u8> {
        self.vars
            .iter()
            .position(|v| v == x)
            .map(|i| i as u8)
            .ok_or_else(|| format!("unbound name {x}"))
    }
    fn atom(&mut self, d: u16) -> R<N> {
        check(d < 48, "nesting limit")?;
        if self.eat("(") {
            let n = self.expr(d + 1)?;
            self.want(")")?;
            return Ok(n);
        }
        if self.eat("S") {
            return Ok(succ(self.atom(d + 1)?));
        }
        if self.eat("O") {
            return Ok(Zero);
        }
        let x = self.take()?;
        if let Ok(n) = x.parse::<usize>() {
            check(n <= 112, "numeral limit")?;
            return Ok((0..n).fold(Zero, |a, _| succ(a)));
        }
        Ok(Var(self.var(&x)?))
    }
    fn expr(&mut self, d: u16) -> R<N> {
        let mut x = self.atom(d)?;
        let mut k = 0;
        while self.eat("+") {
            k += 1;
            check(k <= 32, "expression limit")?;
            x = plus(x, self.atom(d)?)
        }
        Ok(x)
    }
    fn theorem(&mut self, num: usize) -> R<Theorem> {
        self.vars.clear();
        let name = if self.eat("Goal") {
            format!("Unnamed_thm{num}")
        } else {
            check(
                self.eat("Theorem") || self.eat("Lemma") || self.eat("Example"),
                "expected theorem",
            )?;
            let n = self.ident()?;
            self.want(":")?;
            n
        };
        while self.eat("forall") {
            let old = self.vars.len();
            while !self.eat(":") {
                let v = self.ident()?;
                check(
                    self.vars.len() < 24 && !self.vars.contains(&v),
                    "invalid binder",
                )?;
                self.vars.push(v)
            }
            check(old < self.vars.len(), "empty binder")?;
            self.want("nat")?;
            self.want(",")?
        }
        let (goal, atom) = if self.eat("True") {
            (None, Some(Atom::True))
        } else if self.eat("False") {
            (None, Some(Atom::False))
        } else {
            let x = self.expr(0)?;
            self.want("=")?;
            (Some((x, self.expr(0)?)), None)
        };
        self.want(".")?;
        if self.eat("Proof") {
            self.want(".")?
        }
        let arity = self.vars.len() as u8;
        let mut derivation = Vec::new();
        let mut introduced = 0;
        while !self.eat("Qed") && !self.eat("Defined") {
            self.eat("-");
            let op = self.take()?;
            match op.as_str() {
                "intro" | "intros" => {
                    if self.eat(".") {
                        introduced = self.vars.len();
                        continue;
                    }
                    while !self.eat(".") {
                        let name = self.ident()?;
                        check(
                            introduced < self.vars.len()
                                && !self.vars[..introduced].contains(&name),
                            "bad introduction",
                        )?;
                        self.vars[introduced] = name;
                        introduced += 1
                    }
                    continue;
                }
                "simpl" | "cbn" => {}
                "induction" => {
                    let n = self.ident()?;
                    let k = self.var(&n)?;
                    introduced = introduced.max(k as usize + 1);
                    let h = if self.eat("as") {
                        self.want("[")?;
                        self.want("|")?;
                        let x = self.ident()?;
                        self.vars[k as usize] = x;
                        let h = self.ident()?;
                        self.want("]")?;
                        h
                    } else {
                        format!("IH{n}")
                    };
                    derivation.push(Rule::Induct(k, h))
                }
                "reflexivity" => derivation.push(Rule::Refl),
                "symmetry" => derivation.push(Rule::Symmetry),
                "rewrite" => loop {
                    let rev = self.eat("<-");
                    derivation.push(Rule::Rewrite(self.ident()?, rev));
                    if !self.eat(",") {
                        break;
                    }
                },
                "apply" | "exact" => derivation.push(Rule::Apply(self.ident()?)),
                _ => return Err(format!("unsupported or invalid proof step {op}")),
            }
            self.want(".")?
        }
        self.want(".")?;
        Ok(Theorem {
            name,
            arity,
            goal,
            atom,
            derivation,
        })
    }
}
fn compile(s: &str) -> R<Vec<u8>> {
    let mut p = Parse {
        t: tokens(s)?,
        idx: 0,
        vars: Vec::new(),
    };
    let mut lib = Library {
        arith: false,
        theorems: Vec::new(),
    };
    while p.idx < p.t.len() {
        if p.eat("Require") {
            p.want("Import")?;
            p.want("Arith")?;
            p.want(".")?;
            check(lib.theorems.is_empty(), "late import")?;
            lib.arith = true
        } else {
            lib.theorems.push(p.theorem(lib.theorems.len())?)
        }
    }
    kernel(&lib)?;
    pack(VO, &lib)
}
fn load(b: &[u8]) -> R<()> {
    let lib: Library = unpack(VO, b)?;
    kernel(&lib)
}
fn operands<'a>(cmd: &str, args: &'a [String]) -> R<(&'a str, Option<String>)> {
    let [file] = args else {
        return Err("expected one source or object".into());
    };
    if cmd == "coqchk" {
        return Ok((file, None));
    }
    let stem = file.strip_suffix(".v").ok_or("expected a .v file")?;
    Ok((file, Some(format!("{stem}.vo"))))
}

pub(super) fn inputs(fs: &NativeRequest, cmd: &str, args: &[String], paths: &mut Set<String>) {
    if let Ok((file, output)) = operands(cmd, args)
        && let Ok(p) = fs.path(file)
    {
        paths.insert(p);
        // An existing object controls the mode and permission of the write.
        if let Some(dest) = output
            && let Ok(p) = fs.path(&dest)
        {
            paths.insert(p);
        }
    }
}

pub(super) fn run(fs: &mut Fs, cmd: &str, args: &[String]) -> R<()> {
    let (file, output) = operands(cmd, args)?;
    let Some(dest) = output else {
        return load(fs.read(file)?);
    };
    let bytes = compile(fs.text(file)?)?;
    load(&bytes)?;
    fs.write(&dest, bytes, 0o644)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn constants() {
        let b =
            compile("Lemma unit : True. Proof. exact I. Qed. Goal True. exact unit. Qed.").unwrap();
        load(&b).unwrap();
        assert!(
            compile("Goal False. Proof. exact I. Qed.")
                .unwrap_err()
                .contains("expected False")
        );
        load(&compile("Goal 99 + 1 = 100. Proof. reflexivity. Qed.").unwrap()).unwrap();
    }
    #[test]
    fn arithmetic() {
        let s = "Require Import Arith. Lemma id : forall k : nat, k + 0 = k. Proof. intros n. induction n as [|p H]. - reflexivity. - simpl. rewrite H. reflexivity. Qed.";
        let b = compile(s).unwrap();
        load(&b).unwrap();
        assert!(compile(&s.replace("+ 0", "+ 1")).is_err());
        let mut l: Library = unpack(VO, &b).unwrap();
        l.theorems[0].derivation.remove(2);
        assert!(load(&pack(VO, &l).unwrap()).is_err());
    }
    #[test]
    fn errors() {
        for s in [
            "Goal 1 = 2. reflexivity. Qed.",
            "Goal 1 = 1. admit. Qed.",
            "Goal False. exact I. Qed.",
            "Goal x = x. reflexivity. Qed.",
            "Goal 1 = 1. Qed.",
        ] {
            assert!(compile(s).is_err())
        }
        load(&compile("Goal 93 + 1 = 94. reflexivity. Qed.").unwrap()).unwrap()
    }
}
