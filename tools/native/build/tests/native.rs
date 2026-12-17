use std::collections::BTreeMap;
use wagent_native_build::{inputs_native, invoke, invoke_native, is_executable};
use wagent_native_protocol::{
    self as protocol, Context, NativeFile, NativeRequest, NativeResponse, Response,
};

fn request(args: &str, files: &[(&str, &str)]) -> NativeRequest {
    NativeRequest {
        v: 1,
        cwd: "/w".into(),
        argv: args.split_whitespace().map(String::from).collect(),
        files: files
            .iter()
            .map(|(p, s)| {
                (
                    format!("/w/{p}"),
                    NativeFile {
                        mode: 0o644,
                        data: s.as_bytes().to_vec(),
                    },
                )
            })
            .collect(),
        dirs: BTreeMap::from([("/w".into(), 0o755)]),
        ..Default::default()
    }
}
fn run(i: NativeRequest) -> NativeResponse {
    invoke_native(i, Context::default()).unwrap()
}
#[test]
fn sparse_make_compile_link_and_execute() {
    let rules = "all: bin\nbin: main.o\n\t@gfortran -o $@ $<\nmain.o: main.f90\n\t@gfortran -c $<";
    let mut i = request("make", &[("Makefile", rules)]);
    assert!(inputs_native(&i).iter().any(|p| p == "/w/main.f90"));
    for x in [4, 9] {
        let src = format!("program p\ninteger x\nread(*,*) x\nprint '(I0)',x*{x}\nend");
        i.files.extend(request("", &[("main.f90", &src)]).files);
        let r = run(i.clone());
        assert_eq!(r.status, 0, "{:?}", r.stderr);
        assert!(is_executable(&r.writes["/w/bin"].data));
        assert_eq!(r.writes["/w/bin"].mode, 0o755);
        let mut exec = request("./bin", &[]);
        exec.files = r.writes;
        exec.stdin = b"17\n".to_vec();
        assert_eq!(run(exec).stdout, format!("{}\n", 17 * x).as_bytes());
    }
}
#[test]
fn includes_changes_and_failures() {
    for args in [
        "gfortran -Ilib -c x.f90",
        "gfortran -I lib -c x.f90",
        "make",
    ] {
        let mut i = request(
            args,
            &[
                ("Makefile", "x.o: x.f90\n\tgfortran -Ilib -c $<"),
                ("x.f90", "program p\nuse ARITH\nend"),
            ],
        );
        i.dirs.insert("/w/lib".into(), 0o755);
        assert!(inputs_native(&i).contains(&"/w/lib/arith.mod".into()));
        assert_ne!(run(i.clone()).status, 0);
        i.files.get_mut("/w/x.f90").unwrap().data = b"program p\nend".to_vec();
        assert!(!inputs_native(&i).contains(&"/w/lib/arith.mod".into()));
        assert_eq!(run(i).status, 0);
    }
}
#[test]
fn reachable_scripts_only() {
    let mut i = request(
        "vim -Nu NONE -es -S start",
        &[("unrelated.vim", "source secret")],
    );
    assert_eq!(inputs_native(&i), ["/w/start"]);
    i.files.extend(
        request(
            "",
            &[
                ("start", "source middle | source middle"),
                ("middle", "so end"),
            ],
        )
        .files,
    );
    assert_eq!(inputs_native(&i), ["/w/end"]);
    i.files
        .extend(request("", &[("end", "so start\nedit result")]).files);
    assert_eq!(inputs_native(&i), ["/w/result"]);
    i.files.get_mut("/w/end").unwrap().mode = 0;
    assert!(inputs_native(&i).is_empty());
    i.files.get_mut("/w/end").unwrap().mode = 0o600;
    i.files.get_mut("/w/end").unwrap().data = b"call writefile(['value'],'result')".to_vec();
    let r = run(i);
    assert_eq!(r.status, 0);
    assert_eq!(r.writes["/w/result"].data, b"value\n");
}
#[test]
fn only_original_deletes_and_no_cancelled_effects() {
    let seq = "all:\n\t@rm -f a.vo\n\t@coqc a.v\n\t@rm a.vo";
    let mut i = request(
        "make",
        &[("Makefile", seq), ("a.v", "Goal True. exact I. Qed.")],
    );
    assert!(run(i.clone()).removes.is_empty());
    i.files.extend(request("", &[("a.vo", "old")]).files);
    let r = run(i.clone());
    assert_eq!(r.status, 0);
    assert_eq!(r.removes, ["/w/a.vo"]);
    assert!(r.writes.is_empty());
    let polls = std::cell::Cell::new(0);
    let cancelled = || {
        polls.set(polls.get() + 1);
        polls.get() > 2
    };
    let r = invoke_native(
        i,
        Context {
            cancelled: &cancelled,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(r.status, 130);
    assert!(r.stdout.is_empty() && r.removes.is_empty() && r.writes.is_empty());
}
#[test]
fn wire_defaults_extensions_limits_and_errors() {
    let raw = br#"{"v":1,"argv":["make"],"cwd":"/","extension":true}"#;
    let err = |b: &[u8]| {
        let r: Response = serde_json::from_slice(&invoke(b).unwrap()).unwrap();
        assert_eq!(r.status, 2);
        String::from_utf8(protocol::decode(&r.stderr_b64, 128).unwrap()).unwrap()
    };
    assert!(
        protocol::parse_request(raw, raw.len())
            .unwrap()
            .files
            .is_empty()
    );
    assert_eq!(
        protocol::parse_request(raw, raw.len() - 1),
        Err(protocol::Error::Limit)
    );
    assert_eq!(err(raw), "invalid build request\n");
    let mut i = serde_json::json!({"v":256,"argv":["make"],"cwd":"/","env":{},"stdin_b64":"","files":{"/a":{"mode":420,"data_b64":"AA==","extra":0}},"dirs":{},"extra":true});
    assert_eq!(err(&serde_json::to_vec(&i).unwrap()), "invalid request\n");
    i["v"] = 1.into();
    i["files"]["/a"]["data_b64"] = "AB==".into();
    assert_eq!(err(&serde_json::to_vec(&i).unwrap()), "bad file\n");
    i["stdin_b64"] = "???".into();
    assert_eq!(err(&serde_json::to_vec(&i).unwrap()), "bad stdin\n");
    assert_eq!(err(&vec![0; 3 * 1024 * 1024 + 1]), "request too large\n");
    assert!(invoke_native(request("unknown", &[]), Context::default()).is_none());
    assert_eq!(run(request("", &[])).stderr, b"empty argv\n");
    for len in 0..10 {
        let data = vec![255; len];
        let s = protocol::encode(&data, len).unwrap();
        assert_eq!(protocol::decode(&s, len).unwrap(), data);
        if len > 0 {
            assert_eq!(protocol::decode(&s, len - 1), Err(protocol::Error::Limit))
        }
    }
    let mut i = request("make", &[("a", "a")]);
    i.stdin = vec![0; 1024 * 1024];
    assert_eq!(run(i).stderr, b"input limit\n");
    assert!(!protocol::valid_mode(0o10000));
    assert!(!protocol::valid_path("/w/../d"));
}
