//! Single invocation per process. Fixture transport sits outside the measured interval.
mod meter;
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use meter::{Hooks, View, measure};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    io::{self, Read},
    rc::Rc,
};

fn bytes(v: &Value) -> Vec<u8> {
    B64.decode(v.as_str().unwrap()).unwrap()
}
fn files(v: &Value) -> BTreeMap<String, (u16, Vec<u8>)> {
    v["files"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(p, f)| {
            (
                p.clone(),
                (f["mode"].as_u64().unwrap() as u16, bytes(&f["data_b64"])),
            )
        })
        .collect()
}
fn response(status: i32, out: &[u8], err: &[u8], writes: BTreeMap<String, Value>) -> Value {
    json!({"v":1,"status":status,"stdout_b64":B64.encode(out),"stderr_b64":B64.encode(err),
        "writes":writes,"mkdirs":{},"removes":[]})
}
fn session(v: Value, h: Rc<Hooks>) -> (Value, Value) {
    // The wire adapter supplies the workspace root implicitly. A Session
    // asks Workspace::stat for each ancestor, including this root. Preserve
    // explicit permissions and do not invent missing intermediate directories.
    let mut dirs: BTreeMap<String, u16> = serde_json::from_value(v["dirs"].clone()).unwrap();
    dirs.entry("/".into()).or_insert(0o755);
    let mut fs = View {
        h,
        files: files(&v),
        dirs,
        changes: vec![],
    };
    let argv: Vec<String> = serde_json::from_value(v["argv"].clone()).unwrap();
    let (out, m) = meter::execute(
        &mut fs,
        v["cwd"].as_str().unwrap(),
        &argv,
        &bytes(&v["stdin_b64"]),
        serde_json::from_value(v["env"].clone()).unwrap(),
    );
    let writes = fs
        .changes
        .iter()
        .map(|p| {
            let (mode, b) = &fs.files[p];
            (p.clone(), json!({"mode":mode,"data_b64":B64.encode(b)}))
        })
        .collect();
    (response(out.status, &out.stdout, &out.stderr, writes), m)
}

#[cfg(feature = "native")]
fn native(pkg: &str, v: Value, h: Rc<Hooks>) -> (Value, Value) {
    use protocol::{Context, NativeFile, NativeRequest, Snapshot};
    // The core re-exports can still be distinct traits during migration.
    struct Cap(Rc<Hooks>);
    impl protocol::Timer for Cap {
        fn now_ns(&self) -> u64 {
            core_tools::Timer::now_ns(self.0.as_ref())
        }
        fn unix_seconds(&self) -> Option<i64> {
            core_tools::Timer::unix_seconds(self.0.as_ref())
        }
        fn wait_until_ns(&self, d: u64) {
            core_tools::Timer::wait_until_ns(self.0.as_ref(), d)
        }
    }
    impl protocol::Pages for Cap {
        fn size(&self) -> u64 {
            core_tools::Pages::size(self.0.as_ref())
        }
        fn read_exact_at(&self, o: u64, b: &mut [u8]) -> Result<(), String> {
            core_tools::Pages::read_exact_at(self.0.as_ref(), o, b)
        }
    }
    let r = NativeRequest {
        v: v["v"].as_u64().unwrap().try_into().unwrap(),
        cwd: v["cwd"].as_str().unwrap().into(),
        argv: serde_json::from_value(v["argv"].clone()).unwrap(),
        env: serde_json::from_value(v["env"].clone()).unwrap(),
        stdin: bytes(&v["stdin_b64"]),
        dirs: serde_json::from_value(v["dirs"].clone()).unwrap(),
        files: files(&v)
            .into_iter()
            .map(|(p, (mode, data))| (p, NativeFile { mode, data }))
            .collect(),
    };
    let stdin_bytes = r.stdin.len();
    let file_bytes: usize = r.files.values().map(|f| f.data.len()).sum();
    let cap = Cap(h.clone());
    let ctx = Context {
        cancelled: &|| h.check(),
        timer: matches!(h.action.as_str(), "clock" | "stop-wait").then_some(&cap),
        pid: if h.action == "pid" {
            std::num::NonZeroU32::new(431)
        } else {
            None
        },
        snapshot: h.db.as_ref().map(|_| Snapshot {
            path: "/work/catalog".into(),
            mode: 0o444,
            pages: Rc::new(Cap(h.clone())),
        }),
    };
    #[cfg(feature = "raw-build")]
    if h.action == "inputs" {
        let (paths, m) = measure(|| build_tools::inputs_native(&r));
        return (json!(paths), m);
    }
    let cmd = r.argv.first().map(String::as_str).unwrap_or("");
    let owners = [
        #[cfg(feature = "raw-core")]
        ("core", core_tools::owns(cmd)),
        #[cfg(feature = "raw-data")]
        ("data", data_tools::owns(cmd)),
        #[cfg(feature = "raw-language")]
        ("language", language_tools::owns(cmd)),
        #[cfg(feature = "raw-build")]
        ("build", build_tools::owns(cmd)),
    ];
    let (reply, mut m) = measure(|| match pkg {
        #[cfg(feature = "raw-core")]
        "core" => core_tools::invoke_native(r, ctx),
        #[cfg(feature = "raw-data")]
        "data" => data_tools::invoke_native(r, ctx),
        #[cfg(feature = "raw-language")]
        "language" => language_tools::invoke_native(r, ctx),
        #[cfg(feature = "raw-build")]
        "build" => build_tools::invoke_native(r, ctx),
        _ => panic!("unlinked package"),
    });
    m["owners"] = json!(owners);
    m["stdin_bytes"] = json!(stdin_bytes);
    m["file_bytes"] = json!(file_bytes);
    let Some(out) = reply else {
        return (Value::Null, m);
    };
    let mut value = response(
        out.status,
        &out.stdout,
        &out.stderr,
        out.writes
            .into_iter()
            .map(|(p, f)| (p, json!({"mode":f.mode,"data_b64":B64.encode(f.data)})))
            .collect(),
    );
    value["v"] = json!(out.v);
    value["mkdirs"] = json!(out.mkdirs);
    value["removes"] = json!(out.removes);
    (value, m)
}
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut input = vec![];
    io::stdin().read_to_end(&mut input).unwrap();
    let h = Hooks::new(
        args[3].clone(),
        args[4].parse().unwrap(),
        args.get(5).map(|p| std::fs::File::open(p).unwrap()),
    );
    let (result, m) = match args[1].as_str() {
        "calibrate" => {
            let (r, m) = measure(|| {
                if args[2] == "positive" {
                    let wire = serde_json::to_vec(&B64.encode(&input)).unwrap();
                    let value: String = serde_json::from_slice(&wire).unwrap();
                    B64.decode(value).unwrap()
                } else {
                    input.clone()
                }
            });
            (json!(r.len()), m)
        }
        "discover" => {
            let (paths, m) = measure(|| build_tools::inputs(&input));
            (json!(paths), m)
        }
        "wire" => {
            let (r, mut m) = measure(|| match args[2].as_str() {
                "core" => core_tools::invoke(&input),
                "build" => build_tools::invoke(&input),
                "language" => language_tools::invoke(&input),
                "data" => data_tools::invoke(&input),
                _ => panic!("unknown package"),
            });
            m["request_bytes"] = json!(input.len());
            m["reply_bytes"] = json!(r.as_ref().map(Vec::len));
            (json!(r.map(|b| B64.encode(b))), m)
        }
        "session" => session(serde_json::from_slice(&input).unwrap(), h.clone()),
        #[cfg(feature = "native")]
        "raw" => native(&args[2], serde_json::from_slice(&input).unwrap(), h.clone()),
        _ => panic!("unlinked adapter"),
    };
    println!(
        "{}",
        json!({"result":result,"measure":m,"hooks":h.report()})
    );
}
