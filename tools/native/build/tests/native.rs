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

#[test]
fn observe_only_executed_recipes_in_dependency_order() {
    use wagent_native_build::{RecipeEvent::*, invoke_native_with_audit};
    let rules = "FC = gfortran\nall: bin bin\n\t@./bin\nbin: main.o\n\t@$(FC) -o $@ $<\nmain.o: main.f90\n\t@$(FC) -c $<\nunused:\n\tfalse";
    for value in [12, 47] {
        let src = format!("program p\nprint '(I0)',{value}\nend");
        let input = request("make", &[("Makefile", rules), ("main.f90", &src)]);
        let mut events = Vec::new();
        let result =
            invoke_native_with_audit(input.clone(), Context::default(), &mut |e| events.push(e))
                .unwrap();
        assert_eq!(result.status, 0, "{:?}", result.stderr);
        assert_eq!(result.stdout, format!("{value}\n").as_bytes());
        assert_eq!(result, run(input));
        assert_eq!(
            events,
            [
                Enter("gfortran"),
                Return(0),
                Enter("gfortran"),
                Return(0),
                Enter("executable"),
                Return(0)
            ]
        );
    }
}

#[test]
fn observe_ignored_and_fatal_errors_without_executing_future_lines() {
    use wagent_native_build::{RecipeEvent::*, invoke_native_with_audit};
    for (line, tool, status) in [
        ("gfortran -c bad.f90", "gfortran", 1),
        ("rm --bad", "rm", 1),
        ("coqc bad.v", "coqc", 1),
        ("other-tool secret", "unavailable", 127),
    ] {
        let rules = format!("all:\n\t-@false\n\t@{line}\n\t@echo skipped");
        let input = request(
            "make",
            &[
                ("Makefile", &rules),
                ("bad.f90", "not a program"),
                ("bad.v", "Theorem t : 1 = 2. Proof. reflexivity. Qed."),
            ],
        );
        let mut events = Vec::new();
        let result =
            invoke_native_with_audit(input.clone(), Context::default(), &mut |e| events.push(e))
                .unwrap();
        assert_eq!(result.status, 2);
        assert_eq!(result, run(input));
        assert_eq!(
            events,
            [Enter("false"), Return(1), Enter(tool), Return(status)]
        );
    }
}

#[test]
fn no_recipe_events_on_pre_execution_failure() {
    use wagent_native_build::invoke_native_with_audit;
    let mut reject = |_| panic!("unexpected child command");
    let missing = request("make", &[("Makefile", "all: missing\n\t@true")]);
    assert_eq!(
        invoke_native_with_audit(missing, Context::default(), &mut reject)
            .unwrap()
            .status,
        2
    );
    let cancelled = Context {
        cancelled: &|| true,
        ..Default::default()
    };
    let req = request("make", &[("Makefile", "all:\n\t@echo ignored")]);
    assert_eq!(
        invoke_native_with_audit(req, cancelled, &mut reject)
            .unwrap()
            .status,
        130
    );
}

#[test]
fn compiler_operands_and_search_paths_are_local_to_the_recipe() {
    let rules = "all:\n\tgfortran -c -I left -o dest.f90 a.f90\n\tgfortran -c -Iright b.f90";
    let mut i = request(
        "make",
        &[
            ("Makefile", rules),
            ("a.f90", "program a\nuse first\nend"),
            ("b.f90", "program b\nuse second\nend"),
            ("dest.f90", "use unrelated"),
        ],
    );
    let hints = inputs_native(&i);
    assert!(hints.contains(&"/w/left/first.mod".into()));
    assert!(hints.contains(&"/w/right/second.mod".into()));
    assert!(!hints.iter().any(|p| p.ends_with("unrelated.mod")
        || p.ends_with("left/second.mod")
        || p.ends_with("right/first.mod")));
    i.argv = "gfortran -c -o dest.f90 a.f90"
        .split_whitespace()
        .map(String::from)
        .collect();
    i.files.get_mut("/w/a.f90").unwrap().data = b"program a\nend".to_vec();
    i.files.remove("/w/dest.f90");
    assert_eq!(inputs_native(&i), ["/w/dest.f90"]);
    // Load existing output metadata for the write permission check.
    i.files.insert(
        "/w/dest.f90".into(),
        NativeFile {
            mode: 0o444,
            data: b"use unrelated".to_vec(),
        },
    );
    assert!(inputs_native(&i).is_empty());
    let r = run(i);
    assert_eq!(r.status, 1);
    assert!(String::from_utf8_lossy(&r.stderr).contains("Permission denied"));
}
#[test]
fn compiler_rejects_invalid_options_before_reading_operands() {
    for argv in [
        "gfortran -o",
        "gfortran -I",
        "gfortran -c -o out a.f90 b.f90",
        "gfortran -fake secret.f90",
        "gfortran -I dir",
    ] {
        let i = request(argv, &[]);
        assert!(inputs_native(&i).is_empty(), "{argv}");
        assert_eq!(run(i).status, 1);
    }
    let i = request("make -f old -f final", &[]);
    assert_eq!(inputs_native(&i), ["/w/final"]);
}

#[test]
fn sparse_proof_operands_include_existing_output_permissions() {
    let mut i = request("coqc ./num.v", &[]);
    assert_eq!(inputs_native(&i), ["/w/num.v", "/w/num.vo"]);
    let proof = "Goal 7 = 7. reflexivity. Qed.";
    i.files.extend(request("", &[("num.v", proof)]).files);
    assert_eq!(inputs_native(&i), ["/w/num.vo"]);
    let mut check = request("coqchk num.vo", &[]);
    assert_eq!(inputs_native(&check), ["/w/num.vo"]);
    let result = run(i.clone());
    assert_eq!(result.status, 0);
    check.files = result.writes;
    assert!(inputs_native(&check).is_empty());
    assert_eq!(run(check).status, 0);

    let recipe = "all:\n\t@coqc num.v";
    for (mut cmd, expected) in [
        (i, 1),
        (
            request("make", &[("Makefile", recipe), ("num.v", proof)]),
            2,
        ),
    ] {
        assert!(inputs_native(&cmd).contains(&"/w/num.vo".into()));
        cmd.files.insert(
            "/w/num.vo".into(),
            NativeFile {
                mode: 0o444,
                data: vec![],
            },
        );
        let result = run(cmd);
        assert_eq!(result.status, expected);
        assert!(result.writes.is_empty());
        assert!(String::from_utf8_lossy(&result.stderr).contains("Permission denied"));
    }
}

#[test]
fn sparse_editor_stages_initial_buffer_and_selected_log() {
    for name in ["vim", "nvim"] {
        let mut i = request(
            &format!("{name} -Nu NONE -i NONE -es -V1unused -V2log ./existing -c w -S setup"),
            &[],
        );
        assert_eq!(inputs_native(&i), ["/w/existing", "/w/log", "/w/setup"]);
        i.files.extend(
            request(
                "",
                &[("existing", "old\n"), ("log", "before\n"), ("setup", "q!")],
            )
            .files,
        );
        assert!(inputs_native(&i).is_empty());
        let result = run(i);
        assert_eq!(result.status, 0, "{:?}", result.stderr);
        assert_eq!(result.writes["/w/existing"].data, b"old\n");
        assert_eq!(result.writes["/w/log"].data, b"before\nsourcing setup\n");
        assert_eq!(result.writes.len(), 2);
    }
}

#[test]
fn sparse_invalid_invocations_do_not_request_files() {
    for args in [
        "coqc bad.txt",
        "coqchk one.vo two.vo",
        "coqc one.v two.v",
        "vim -S init -u custom",
        "vim -S init -V2",
        "vim -S init -c",
        "nvim -S init first second",
        "vim -S init -Vbad",
        "nvim file",
        "vim -S first -c a -c b -c c -c d -c e -c f -c g -c h -c i -S last",
    ] {
        let i = request(args, &[]);
        assert!(inputs_native(&i).is_empty(), "{args}");
        assert_eq!(run(i).status, 1, "{args}");
    }
}

#[test]
fn sparse_source_name_is_not_a_compatibility_flag() {
    let script = "let words=[\n\\ 'one',\n\\ ]\ncall writefile(words,'items')";
    let mut i = request("vim -es -S -u", &[]);
    assert_eq!(inputs_native(&i), ["/w/-u"]);
    i.files.extend(request("", &[("-u", script)]).files);
    assert_eq!(inputs_native(&i), ["/w/items"]);
    let r = run(i);
    assert_eq!(r.status, 0, "{:?}", r.stderr);
    assert_eq!(r.writes["/w/items"].data, b"one\n");
}

#[test]
fn sparse_editor_discovers_write_targets_without_treating_flags_as_paths() {
    let mut i = request("nvim -es initial -c", &[]);
    i.argv
        .push("w copy | call writefile(['one', 'two,three'], 'log,1', 'a')".into());
    assert_eq!(inputs_native(&i), ["/w/copy", "/w/initial", "/w/log,1"]);
    i.files
        .extend(request("", &[("initial", "hello"), ("log,1", "old\n")]).files);
    let r = run(i);
    assert_eq!(r.status, 0, "{:?}", r.stderr);
    assert_eq!(r.writes["/w/copy"].data, b"hello");
    assert_eq!(r.writes["/w/log,1"].data, b"old\none\ntwo,three\n");
}

#[test]
fn sparse_editor_preserves_literal_source_operands() {
    let mut i = request("vim -es -S", &[]);
    i.argv.push("setup | start ".into());
    assert_eq!(inputs_native(&i), ["/w/setup | start "]);
    i.files.extend(
        request(
            "",
            &[("setup | start ", "redir! > seen\nhelp winlayout\nredir END")],
        )
        .files,
    );
    assert_eq!(inputs_native(&i), ["/w/seen"]);
    let r = run(i);
    assert_eq!(r.status, 0, "{:?}", r.stderr);
    assert!(r.writes["/w/seen"].data.starts_with(b"winlayout("));
}
