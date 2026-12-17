//! Native jq parser, evaluator and bounded JSON renderer.
use super::*;
use jaq_core::{
    Compiler, Ctx, Vars, data,
    load::{Arena, File as Program, Loader},
    unwrap_valr,
};
use jaq_json::Val;

#[derive(Default)]
struct Options {
    raw: bool,
    raw_in: bool,
    slurp: bool,
    join: bool,
    sorted: bool,
    null: bool,
    exit: bool,
    indent: Option<String>,
}
fn pretty(out: &mut Vec<u8>, v: &Val, o: &Options, level: usize) -> Result<()> {
    if level > 96 {
        return Err("JSON nesting limit".into());
    }
    let nl = |out: &mut Vec<u8>, n: usize| -> Result<()> {
        if let Some(indent) = &o.indent {
            extend(out, b"\n")?;
            for _ in 0..n {
                extend(out, indent.as_bytes())?
            }
        }
        Ok(())
    };
    match v {
        Val::Arr(xs) => {
            extend(out, b"[")?;
            for (i, x) in xs.iter().enumerate() {
                if i != 0 {
                    extend(out, b",")?
                }
                nl(out, level + 1)?;
                pretty(out, x, o, level + 1)?
            }
            if !xs.is_empty() {
                nl(out, level)?
            }
            extend(out, b"]")
        }
        Val::Obj(xs) => {
            extend(out, b"{")?;
            let mut kv: Vec<_> = xs.iter().collect();
            if o.sorted {
                kv.sort_unstable_by_key(|(k, _)| *k)
            }
            for (i, (k, x)) in kv.into_iter().enumerate() {
                if i != 0 {
                    extend(out, b",")?
                }
                nl(out, level + 1)?;
                if !matches!(k, Val::TStr(_)) {
                    return Err("invalid object key".into());
                }
                pretty(out, k, o, level + 1)?;
                extend(out, if o.indent.is_some() { b": " } else { b":" })?;
                pretty(out, x, o, level + 1)?
            }
            if !xs.is_empty() {
                nl(out, level)?
            }
            extend(out, b"}")
        }
        Val::TStr(s) => extend(
            out,
            &serde_json::to_vec(&String::from_utf8_lossy(s)).map_err(|_| "invalid string")?,
        ),
        Val::BStr(_) => Err("invalid JSON byte string".into()),
        _ => extend(out, v.to_string().as_bytes()),
    }
}

pub(super) struct Args<'a> {
    program: Source<'a>,
    files: Vec<&'a str>,
    vars: Vec<(String, Val)>,
    o: Options,
}
impl<'a> Args<'a> {
    pub(super) fn parse(argv: &[&'a str]) -> Result<Self> {
        let mut o = Options {
            indent: Some("  ".into()),
            ..Default::default()
        };
        let mut args = argv.iter().copied();
        let mut program = None;
        let mut files = vec![];
        let mut vars = vec![];
        let mut end = false;
        while let Some(x) = args.next() {
            if !end && x.starts_with('-') && x != "-" {
                let flags = match x {
                    "--" => {
                        end = true;
                        continue;
                    }
                    "-f" | "--from-file" => {
                        program = Some(Source::File(args.next().ok_or("missing filter file")?));
                        continue;
                    }
                    "--arg" | "--argjson" => {
                        let k = args.next().ok_or("missing argument name")?;
                        let v = args.next().ok_or("missing argument value")?;
                        let val = if x == "--arg" {
                            Val::from(v.to_string())
                        } else {
                            serde_json::from_str(v).map_err(|_| "invalid JSON argument")?
                        };
                        vars.push((format!("${k}"), val));
                        continue;
                    }
                    "--indent" => {
                        let n = args
                            .next()
                            .ok_or("missing indent")?
                            .parse::<usize>()
                            .map_err(|_| "invalid indent")?;
                        if n > 7 {
                            return Err("invalid indent".into());
                        }
                        o.indent = (n > 0).then(|| " ".repeat(n));
                        continue;
                    }
                    "--slurp" => "s",
                    "--raw-output" => "r",
                    "--raw-input" => "R",
                    "--compact-output" => "c",
                    "--exit-status" => "e",
                    "--sort-keys" => "S",
                    "--join-output" => "j",
                    "--null-input" => "n",
                    "--tab" => {
                        o.indent = Some("\t".into());
                        continue;
                    }
                    _ => &x[1..],
                };
                for ch in flags.chars() {
                    match ch {
                        's' => o.slurp = true,
                        'r' => o.raw = true,
                        'R' => o.raw_in = true,
                        'c' => o.indent = None,
                        'e' => o.exit = true,
                        'S' => o.sorted = true,
                        'n' => o.null = true,
                        'j' => {
                            o.join = true;
                            o.raw = true
                        }
                        'M' => (),
                        _ => return Err(format!("unknown option {x}")),
                    }
                }
            } else if program.is_none() {
                program = Some(Source::Inline(x))
            } else {
                files.push(x)
            }
        }
        let program = program.unwrap_or(Source::Inline("."));
        Ok(Self {
            program,
            files,
            vars,
            o,
        })
    }
    pub(super) fn inputs(&self) -> Inputs<'a> {
        let mut inputs = if self.o.null {
            Inputs::default()
        } else {
            Inputs::data(&self.files)
        };
        if let Source::File(path) = self.program {
            inputs.files.push(path);
        }
        inputs
    }
}
impl Args<'_> {
    pub(super) fn run(self, c: &mut Context) -> Result<()> {
        let Self {
            program,
            files,
            vars,
            o,
        } = self;
        let script;
        let code = match program {
            Source::Inline(code) => code,
            Source::File(p) => {
                script = c.bytes(p)?;
                core::str::from_utf8(&script).map_err(|_| "invalid filter")?
            }
        };
        if code.len() > 16384 {
            return Err("filter size limit".into());
        }
        let defs = jaq_core::defs()
            .chain(jaq_std::defs().filter(|d| match d.name {
                "split" => d.args.len() == 1,
                "stderr" | "debug" | "halt_error" | "logb" | "significand" | "pow10" | "drem"
                | "nexttoward" | "scalb" | "gamma" | "test" | "scan_" | "match" | "capture"
                | "splits" | "sub" | "gsub" | "scan" | "todate" | "fromdate" | "@html"
                | "@htmld" | "@uri" | "@urid" | "@base64" | "@base64d" => false,
                _ => true,
            }))
            .chain(jaq_json::defs());
        let funs = jaq_core::funs()
            .chain(jaq_std::base_funs())
            .chain(jaq_json::funs());
        let arena = Arena::default();
        let loader = Loader::new(defs);
        let modules = match loader.load(&arena, Program { code, path: () }) {
            Ok(v) => v,
            Err(_) => {
                c.error(3, "jq: filter parse error");
                return Ok(());
            }
        };
        let compiled = Compiler::default()
            .with_funs(funs)
            .with_global_vars(vars.iter().map(|(k, _)| k.as_str()))
            .compile(modules);
        let filter = match compiled {
            Ok(f) => f,
            Err(e) => {
                c.error(
                    3,
                    &format!("jq: filter compile error: {:?}", e.first().map(|v| &v.1)),
                );
                return Ok(());
            }
        };
        let ctx = Ctx::<data::JustLut<Val>>::new(
            &filter.lut,
            Vars::new(vars.iter().map(|(_, v)| v.clone())),
        );
        check_cancel(c.cancel)?;
        let mut last = 4;
        let mut count = 0;
        let mut budget = Budget::after_poll(c.cancel);
        let mut eval = |input: Val, c: &mut Context| -> Result<()> {
            budget.tick()?;
            for res in filter.id.run((ctx.clone(), input)).map(unwrap_valr) {
                budget.tick()?;
                count += 1;
                if count > 65536 {
                    return Err("output count limit".into());
                }
                let v = res.map_err(|e| format!("{e}"))?;
                last = i32::from(matches!(v, Val::Null | Val::Bool(false)));
                if o.raw
                    && let Val::TStr(ref s) = v
                {
                    c.emit(s)?
                } else {
                    pretty(&mut c.out, &v, &o, 0)?
                }
                if !o.join {
                    c.emit(b"\n")?
                }
            }
            Ok(())
        };
        let result = (|| -> Result<()> {
            if o.null {
                return eval(Val::Null, c);
            }
            let mut vals = vec![];
            let mut text = vec![];
            let mut used = 0;
            for file in operands(files) {
                let bytes = c.input(file)?;
                used += bytes.len();
                if used > LIMIT {
                    return Err("input limit".into());
                }
                if o.raw_in {
                    if o.slurp {
                        extend(&mut text, &bytes)?
                    } else {
                        for b in bytes.split_inclusive(|v| *v == 10) {
                            eval(
                                Val::from(
                                    String::from_utf8_lossy(b.strip_suffix(b"\n").unwrap_or(b))
                                        .into_owned(),
                                ),
                                c,
                            )?
                        }
                    }
                } else {
                    for value in serde_json::Deserializer::from_slice(&bytes).into_iter::<Val>() {
                        let Ok(v) = value else {
                            c.error(4, "jq: parse error: invalid JSON");
                            return Ok(());
                        };
                        if o.slurp { vals.push(v) } else { eval(v, c)? }
                    }
                }
            }
            if o.slurp {
                eval(
                    if o.raw_in {
                        Val::from(String::from_utf8_lossy(&text).into_owned())
                    } else {
                        vals.into_iter().collect()
                    },
                    c,
                )?
            }
            Ok(())
        })();
        if let Err(e) = result {
            c.error(
                if e.contains("No such file") || e.contains("Permission denied") {
                    2
                } else {
                    5
                },
                &format!("jq: {e}"),
            )
        } else if o.exit && c.status == 0 {
            c.status = last
        }
        Ok(())
    }
}
