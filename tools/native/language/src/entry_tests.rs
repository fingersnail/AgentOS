//! End-to-end tests through both raw and legacy entry points.
use super::*;

fn input(args: &[&str], files: &[(&str, &str)]) -> NativeRequest {
    NativeRequest {
        v: 1,
        argv: args.iter().map(|s| s.to_string()).collect(),
        cwd: "/work".into(),
        env: BTreeMap::from([("PYTHONPATH".into(), "lib".into())]),
        files: files
            .iter()
            .map(|(path, source)| {
                (
                    path.to_string(),
                    NativeFile {
                        data: source.as_bytes().to_vec(),
                        mode: 0o644,
                    },
                )
            })
            .collect(),
        ..NativeRequest::default()
    }
}

fn run(req: NativeRequest) -> NativeResponse {
    invoke_native(req, Context::default()).unwrap()
}

#[test]
fn package_anchors_children_and_runs_parent_before_lookup() {
    for name in ["nebula", "alt_project"] {
        let init = format!("/work/{name}/__init__.py");
        let outsider = format!("/work/lib/{name}/thing.py");
        let files = [
            (init.as_str(), "print('init')\n__file__='lib/fake.py'\n"),
            (outsider.as_str(), "print('wrong root')"),
        ];
        for expr in [
            format!("import {name}.thing"),
            format!("from {name} import thing"),
        ] {
            let r = run(input(&["/bin/python3", "-Bu", "-c", &expr], &files));
            assert_eq!(r.status, 1);
            assert_eq!(r.stdout, b"init\n");
            assert!(r.stderr.starts_with(if expr.starts_with("from") {
                b"ImportError:"
            } else {
                b"ModuleNotFoundError:"
            }));
        }
    }
}

#[test]
fn module_startup_preserves_argv_and_single_initialization() {
    let req = input(
        &["python", "-Bu", "-m", "garden", "-c", "--", "17"],
        &[
            (
                "/work/garden/__init__.py",
                "import sys\nprint(sys.argv)\nfrom . import leaf\n",
            ),
            ("/work/garden/leaf.py", "print('leaf')\nvalue=5\n"),
            (
                "/work/garden/__main__.py",
                "from . import leaf\nimport sys\nprint(leaf.value,sys.argv[0],sys.argv[3])\n",
            ),
        ],
    );
    let r = run(req);
    assert_eq!(r.status, 0, "{}", String::from_utf8_lossy(&r.stderr));
    assert_eq!(
        r.stdout,
        b"['-m', '-c', '--', '17']\nleaf\n5 /work/garden/__main__.py 17\n"
    );
}

#[test]
fn from_import_does_not_mask_lookup_or_execution_errors() {
    let mut req = input(
        &["python", "-c", "from pkg import bad"],
        &[
            ("/work/pkg/__init__.py", ""),
            (
                "/work/pkg/bad/__init__.py",
                "print('executed')\nimport hidden_dependency\n",
            ),
        ],
    );
    req.dirs.insert("/work/pkg/bad".into(), 0);
    let denied = run(req.clone());
    assert!(
        denied.stderr.starts_with(b"PermissionError:"),
        "{}",
        String::from_utf8_lossy(&denied.stderr)
    );
    assert!(denied.stdout.is_empty());
    req.dirs.insert("/work/pkg/bad".into(), 0o755);
    let missing = run(req);
    assert_eq!(missing.stdout, b"executed\n");
    assert!(
        String::from_utf8_lossy(&missing.stderr).contains("No module named 'hidden_dependency'")
    );
}

#[test]
fn invalid_option_operand_is_a_cli_error_not_a_python_exception() {
    for option in ["-c", "-m"] {
        let mut req = input(&["python3", "-qES", option], &[]);
        req.stdin = b"print('not executed')".to_vec();
        let r = run(req);
        assert_eq!(r.status, 2);
        assert!(r.stdout.is_empty());
        assert!(String::from_utf8_lossy(&r.stderr).contains(option));
    }
}

#[test]
fn console_and_retained_cell_share_top_level_semantics() {
    let mut r = input(&["python3", "-qi"], &[]);
    r.stdin = b"x=3\r\nx+4\r\n_ + 1\r\n".to_vec();
    let finite = run(r);
    let mut vm = Interpreter::new_native(input(&["python"], &[]), Context::default()).unwrap();
    let cell = vm.execute_native("x=3\r\nx+4\r\n_ + 1\r\n", &[]);
    assert_eq!(cell.status, 0);
    assert_eq!(cell.stdout, b"7\n8\n");
    assert_eq!(finite.stdout, cell.stdout);
    assert_eq!(vm.execute_native("raise ValueError('stop')", &[]).status, 1);
    assert_eq!(vm.execute_native("x+_", &[]).stdout, b"11\n");
    assert_eq!(vm.execute_native("raise SystemExit(7)", &[]).status, 7);
    assert!(vm.is_closed());
}

#[test]
fn changed_paths_and_parent_writes_are_visible_at_import_time() {
    let r = run(input(
        &["python", "-c", "import src.child\nprint(src.child.x)"],
        &[(
            "/work/src/__init__.py",
            "open('src/child.py','w').write('x=32')",
        )],
    ));
    assert_eq!(r.status, 0, "{}", String::from_utf8_lossy(&r.stderr));
    assert_eq!(r.stdout, b"32\n");
    let r = run(input(
        &[
            "python",
            "-c",
            "import sys\nsys.path.append('late')\nimport mod\nprint(mod.key)",
        ],
        &[("/work/late/mod.py", "key=18")],
    ));
    assert_eq!(r.stdout, b"18\n");
}

#[test]
fn argv_and_import_roots_belong_to_the_interpreter() {
    let r = run(input(
        &["python", "-m", "package", "left"],
        &[
            (
                "/work/package/__init__.py",
                "import sys\nsys.argv.append('right')\nsys.path.append('late')",
            ),
            (
                "/work/package/__main__.py",
                "import sys\nimport ext\nprint(sys.argv,ext.v)",
            ),
            ("/work/late/ext.py", "v=37"),
        ],
    ));
    assert_eq!(
        r.stdout,
        b"['/work/package/__main__.py', 'left', 'right'] 37\n"
    );
    let mut vm = Interpreter::new_native(input(&["python3"], &[]), Context::default()).unwrap();
    assert_eq!(
        vm.execute_native("import sys\nsys.argv.append('next')", &[])
            .status,
        0
    );
    assert_eq!(vm.execute_native("sys.argv", &[]).stdout, b"['', 'next']\n");
    let other = run(input(&["python", "-c", "import sys; print(sys.argv)"], &[]));
    assert_eq!(other.stdout, b"['-c']\n");
}

#[test]
fn option_values_are_opaque_to_further_option_parsing() {
    for args in [
        &[
            "python3",
            "-qBuc",
            "import sys; print(sys.argv)",
            "--",
            "-m",
            "pip",
        ][..],
        &[
            "/usr/local/bin/python",
            "-cimport sys; print(sys.argv)",
            "--",
            "-m",
            "pip",
        ],
        &[
            "python",
            "-u",
            "-c",
            "import sys; print(sys.argv)",
            "--",
            "-m",
            "pip",
        ],
    ] {
        let r = run(input(args, &[]));
        assert_eq!(
            (r.status, r.stdout.as_slice()),
            (0, b"['-c', '--', '-m', 'pip']\n".as_slice())
        );
    }
    let q = input(
        &["python3", "-BEmvendor", "-S"],
        &[("/work/vendor.py", "import sys; print(sys.argv[1])")],
    );
    assert_eq!(run(q).stdout, b"-S\n");
}

#[test]
fn interrupted_import_never_restarts_or_opens_a_console() {
    use core::cell::Cell;
    let ticks = Cell::new(0);
    let stop = || {
        ticks.set(ticks.get() + 1);
        ticks.get() > 18
    };
    let req = input(
        &["python3", "-qi", "-m", "app"],
        &[
            (
                "/work/app/__init__.py",
                "print('started')\nwhile True:\n    pass\n",
            ),
            ("/work/app/__main__.py", "print('unexpected')"),
        ],
    );
    let r = invoke_native(
        req,
        Context {
            cancelled: &stop,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(r.status, 130);
    assert_eq!(r.stdout, b"started\n");
    assert_eq!(r.stderr, b"KeyboardInterrupt\n");
    let mut vm = Interpreter::new_native(
        input(&["python"], &[]),
        Context {
            cancelled: &stop,
            ..Default::default()
        },
    )
    .unwrap();
    let stopped = vm.execute_native("print('hidden')", &[]);
    assert_eq!(stopped.status, 130);
    assert!(stopped.stdout.is_empty() && vm.is_closed());
}

#[test]
fn module_beats_non_directory_with_same_basename() {
    let r = run(input(
        &["python3", "-c", "from sample import size; print(size)"],
        &[("/work/sample", "unrelated"), ("/work/sample.py", "size=7")],
    ));
    assert_eq!(r.stdout, b"7\n");
}

#[test]
fn foreign_requests_skip_decoding_and_known_failures_do_not_fall_through() {
    let req = br#"{"v":1,"argv":["unknown"],"cwd":"/","stdin_b64":"!!!"}"#;
    assert!(invoke(req).is_none());
    let req = br#"{"v":1,"argv":["python"],"cwd":"/","stdin_b64":"!!!"}"#;
    let out: serde_json::Value = serde_json::from_slice(&invoke(req).unwrap()).unwrap();
    assert_eq!(out["status"], 1);
    assert_eq!(
        decode(out["stderr_b64"].as_str().unwrap()).unwrap(),
        b"invalid base64\n"
    );
}

#[test]
fn line_endings_borrow_standard_source_and_normalize_mixed_files() {
    assert!(matches!(
        syntax::lines("print(5)\n"),
        alloc::borrow::Cow::Borrowed(_)
    ));
    assert_eq!(syntax::lines("a\r\nb\rc\n"), "a\nb\nc\n");
    let r = run(input(
        &["python", "line.py"],
        &[("/work/line.py", "\u{feff}a=2\r\nb=10\rprint(a+b)\n")],
    ));
    assert_eq!(r.stdout, b"12\n");
}

#[test]
fn interactive_compounds_and_retained_cells_use_their_own_display_rules() {
    let code = "for n in range(2):\n    n\n\n3;4\n";
    let mut req = input(&["python", "-qi"], &[]);
    req.stdin = code.as_bytes().to_vec();
    assert_eq!(run(req).stdout, b"0\n1\n3\n4\n");
    let mut handle = Interpreter::new_native(input(&["python"], &[]), Context::default()).unwrap();
    assert_eq!(handle.execute_native(code, &[]).stdout, b"3\n4\n");
    assert_eq!(handle.execute_native("_+n", &[]).stdout, b"5\n");
}

#[test]
fn invalid_control_flow_is_rejected_before_top_level_effects() {
    for tail in ["return 5", "break", "def f(x, x): pass", "10 = 1"] {
        let src = format!("open('early','w').write('changed')\n{tail}\n");
        for args in [
            &["python3", "-c", &src][..],
            &["python", "bad.py"],
            &["python", "-m", "bad"],
            &["python", "-m", "py_compile", "bad.py"],
        ] {
            let result = run(input(args, &[("/work/bad.py", &src)]));
            assert_eq!(result.status, 1);
            assert!(result.writes.is_empty(), "{tail} {args:?}");
            assert!(String::from_utf8_lossy(&result.stderr).contains("SyntaxError"));
        }
    }
}

#[test]
fn staging_consumes_the_selected_command_and_rechecks_workspace_state() {
    let mut req = input(
        &["python3", "-E", "-Bm", "py_compile", "-"],
        &[("/work/script.py", "print(1)")],
    );
    req.stdin = b"script.py\n".to_vec();
    let argv = core::mem::take(&mut req.argv);
    let selected = command(&argv).unwrap();
    let Command::Python(opts) = &selected else {
        panic!()
    };
    assert_eq!(opts.input, PythonInput::Compile);
    assert_eq!(
        opts.compile_inputs(&req.stdin).unwrap(),
        [
            "__pycache__",
            "__pycache__/script.wagent-1.pyc",
            "script.py"
        ]
    );
    let roots = opts
        .search_roots(&req.cwd, None, &req.env)
        .collect::<Vec<_>>();
    assert_eq!(roots, ["/work", wheel::SITE]);
    req.files.get_mut("/work/script.py").unwrap().mode = 0o200;
    let denied = selected.invoke(req, Context::default());
    assert_eq!(denied.status, 1);
    assert!(
        denied.writes.is_empty()
            && String::from_utf8_lossy(&denied.stderr).contains("PermissionError")
    );
    let bad = command(&argv).unwrap().invoke(
        input(&["python", "-c", "print(5)"], &[]),
        Context::default(),
    );
    assert_ne!(bad.status, 0);
    assert!(bad.stdout.is_empty());
}

#[test]
fn process_exit_is_typed_before_display_or_unwinding() {
    for (value, code, err) in [
        ("None", 0, ""),
        ("False", 0, ""),
        ("True", 1, ""),
        ("7", 7, ""),
        ("-1", 255, ""),
        ("263", 7, ""),
        ("'7'", 1, "7\n"),
        ("'0'", 1, "0\n"),
        ("'bad'", 1, "bad\n"),
        ("''", 1, "\n"),
    ] {
        for how in ["sys.exit", "raise SystemExit"] {
            let src = format!("import sys\n{how}({value})\nprint('unreachable')");
            let r = run(input(&["python3", "-c", &src], &[]));
            assert_eq!(
                (r.status, r.stderr.as_slice()),
                (code, err.as_bytes()),
                "{src}"
            );
            assert!(r.stdout.is_empty());
        }
    }
    let mut handle = Interpreter::new_native(input(&["python"], &[]), Context::default()).unwrap();
    let r = handle.execute_native(
        "try:\n    raise SystemExit('23')\nexcept SystemExit as e:\n    saved=e\n    print(str(e))",
        &[],
    );
    assert_eq!(r.stdout, b"23\n");
    assert!(!handle.is_closed());
    let r = handle.execute_native(
        "try:\n    raise SystemExit(23)\nexcept SystemExit:\n    raise saved",
        &[],
    );
    assert_eq!((r.status, r.stderr.as_slice()), (1, b"23\n".as_slice()));
    assert!(handle.is_closed());
}
#[test]
fn text_exit_survives_async_cleanup() {
    let r = run(input(
        &[
            "python3",
            "-c",
            r#"import asyncio,sys
async def main():
    try:
        sys.exit("42")
    finally:
        print("cleanup")
asyncio.run(main())
"#,
        ],
        &[],
    ));
    assert_eq!(r.stdout, b"cleanup\n");
    assert_eq!(r.status, 1);
    assert_eq!(r.stderr, b"42\n");
}

#[test]
fn external_cancel_has_priority_over_a_cleanup_exit() {
    let n = core::cell::Cell::new(0usize);
    let cancel = || {
        n.set(n.get() + 1);
        n.get() > 20
    };
    let r = invoke_native(
        input(
            &[
                "python3",
                "-c",
                r#"try:
    while True:
        pass
finally:
    print("cleanup")
    raise SystemExit(0)
"#,
            ],
            &[],
        ),
        Context {
            cancelled: &cancel,
            ..Context::default()
        },
    )
    .unwrap();
    assert_eq!(r.status, 130);
    assert_eq!(r.stdout, b"cleanup\n");
    assert_eq!(r.stderr, b"KeyboardInterrupt\n");
}

#[test]
fn compiler_plan_uses_one_operand_group_and_stops_at_first_error() {
    let files = [
        ("/work/a.py", "x = 2"),
        ("/work/bad.py", "def bad(:"),
        ("/work/late.py", "print(3)"),
        ("/work/-q", "print(7)"),
    ];
    for args in [
        &["python3", "-Bmpy_compile", "a.py", "-q"][..],
        &["python", "-m", "py_compile", "--quiet", "-q", "a.py"],
        &["python3", "-m", "py_compile", "-qq", "a.py", "--quiet"],
    ] {
        let mut req = input(args, &files);
        let argv = core::mem::take(&mut req.argv);
        let command = command(&argv).unwrap();
        let Command::Python(opts) = &command else {
            panic!()
        };
        assert_eq!(
            opts.compile_inputs(&[]).unwrap(),
            ["__pycache__", "__pycache__/a.wagent-1.pyc", "a.py"]
        );
        let result = command.invoke(req, Context::default());
        assert_eq!(result.status, 0);
        assert_eq!(result.writes.len(), 1);
        assert!(
            result
                .writes
                .contains_key("/work/__pycache__/a.wagent-1.pyc")
        );
    }
    let literal = run(input(&["python", "-mpy_compile", "--", "-q"], &files));
    assert_eq!(literal.status, 0);
    assert!(
        literal
            .writes
            .contains_key("/work/__pycache__/-q.wagent-1.pyc")
    );
    let interleaved = input(&["python", "-mpy_compile", "a.py", "-q", "bad.py"], &files);
    assert!(
        py_compile_inputs(&interleaved.argv, &[])
            .unwrap()
            .is_empty()
    );
    let invalid = run(interleaved);
    assert_eq!(invalid.status, 2);
    assert!(invalid.writes.is_empty());
    let result = run(input(
        &["python", "-qmpy_compile", "a.py", "bad.py", "late.py"],
        &files,
    ));
    assert_eq!(result.status, 1);
    assert!(String::from_utf8_lossy(&result.stderr).contains("bad.py"));
    assert_eq!(result.writes.len(), 1);
    assert!(
        result
            .writes
            .contains_key("/work/__pycache__/a.wagent-1.pyc")
    );
    let quiet = run(input(
        &["python", "-mpy_compile", "missing.py", "--quiet"],
        &files,
    ));
    assert_eq!(quiet.status, 1);
    assert!(quiet.writes.is_empty() && quiet.stderr.is_empty());
}

#[test]
fn compiler_plan_respects_literal_input_and_current_stdin() {
    let mut req = input(
        &["python3", "-mpy_compile", "-"],
        &[
            ("/work/a.py", "print(1)"),
            ("/work/b.py ", "print(2)"),
            ("/work/b.py", "bad ="),
        ],
    );
    let argv = core::mem::take(&mut req.argv);
    let cmd = command(&argv).unwrap();
    let Command::Python(opts) = &cmd else {
        panic!()
    };
    assert!(
        opts.compile_inputs(b"a.py\n")
            .unwrap()
            .contains(&"a.py".to_string())
    );
    req.stdin = b"b.py \r\n".to_vec();
    assert!(
        opts.compile_inputs(&req.stdin)
            .unwrap()
            .contains(&"b.py ".to_string())
    );
    let result = cmd.invoke(req, Context::default());
    assert_eq!(result.status, 0);
    assert_eq!(result.writes.len(), 1);
    assert!(
        result
            .writes
            .contains_key("/work/__pycache__/b.wagent-1.pyc")
    );
    let mut missing = input(
        &["python3", "-mpy_compile", "-q", "-"],
        &[("/work/a.py", "pass")],
    );
    missing.stdin = b"a.py \n".to_vec();
    let res = run(missing);
    assert_eq!(res.status, 1);
    assert!(res.writes.is_empty() && res.stderr.is_empty());
}

#[test]
fn wheel_discovery_and_install_agree_on_names_tags_and_ambiguity() {
    let req = input(
        &[
            "pip",
            "install",
            "--no-index",
            "-f",
            ".",
            "Example.-_MOD==1.2",
        ],
        &[
            ("/work/example_mod-1.2-py3-none-any.whl", "bad zip"),
            ("/work/example_mod-1.3-py3-none-any.whl", "other"),
            (
                "/work/example_mod-1.2-cp312-abi3-linux.whl",
                "native extension",
            ),
        ],
    );
    let plan = wheel_plan(pip_args(&req.argv).unwrap(), &req.env).unwrap();
    let selected: Vec<_> = req
        .files
        .keys()
        .filter(|p| plan.matches(p.rsplit('/').next().unwrap()))
        .collect();
    assert_eq!(selected.len(), 1);
    assert!(selected[0].ends_with("1.2-py3-none-any.whl"));
    let result = run(req.clone());
    assert_eq!(result.status, 1);
    assert!(
        result.writes.is_empty()
            && String::from_utf8_lossy(&result.stderr).contains("invalid wheel")
    );
    let mut ambiguous = req;
    *ambiguous.argv.last_mut().unwrap() = "example-mod".into();
    let result = run(ambiguous);
    assert_eq!(result.status, 1);
    assert!(
        result.writes.is_empty()
            && String::from_utf8_lossy(&result.stderr).contains("pin an exact version")
    );
}

#[test]
fn compiler_cancellation_before_publish_retains_only_completed_files() {
    for (stop, count) in [(1, 0), (3, 0), (5, 1)] {
        let polls = core::cell::Cell::new(0);
        let cancel = || {
            polls.set(polls.get() + 1);
            polls.get() >= stop
        };
        let result = invoke_native(
            input(
                &["python3", "-mpy_compile", "-q", "a.py", "b.py"],
                &[("/work/a.py", "print(1)"), ("/work/b.py", "print(2)")],
            ),
            Context {
                cancelled: &cancel,
                ..Context::default()
            },
        )
        .unwrap();
        assert_eq!(result.status, 130);
        assert_eq!(result.stderr, b"KeyboardInterrupt\n");
        assert_eq!(result.writes.len(), count);
        assert!(
            !result
                .writes
                .contains_key("/work/__pycache__/b.wagent-1.pyc")
        );
    }
}

#[test]
fn offline_science_installs_real_packages_and_records_the_dependency() {
    let result = run(input(&["pip", "install", "pandas"], &[]));
    assert_eq!(
        result.status,
        0,
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let site = "/work/.native/site-packages";
    for name in ["numpy", "pandas"] {
        let info = format!("{site}/{name}-0.1.0+wagent.1.dist-info");
        let manifest = format!("{info}/RECORD");
        let record = core::str::from_utf8(&result.writes[&manifest].data).unwrap();
        for line in record.lines() {
            let mut fields = line.split(',');
            let path = format!("{site}/{}", fields.next().unwrap());
            let bytes = &result.writes[&path].data;
            if path != manifest {
                use sha2::{Digest, Sha256};
                let hash =
                    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(bytes));
                assert_eq!(fields.next().unwrap(), format!("sha256={hash}"));
                assert_eq!(fields.next().unwrap(), bytes.len().to_string());
            }
        }
        assert!(record.contains(&format!("{name}/__init__.py,")));
        assert_eq!(
            result.writes.contains_key(&format!("{info}/REQUESTED")),
            name == "pandas"
        );
        let metadata = &result.writes[&format!("{info}/METADATA")].data;
        assert_eq!(
            String::from_utf8_lossy(metadata).contains("Requires-Dist: numpy==0.1.0+wagent.1"),
            name == "pandas"
        );
    }
    let mut req = input(
        &[
            "python3",
            "-c",
            r#"import pandas as p, numpy as n
print(p.__file__,n.__file__)
print(p.__version__,n.__version__)
print(n.arange(3,11,2).sum(),p.DataFrame({'x':[7,15]})['x'].mean())"#,
        ],
        &[],
    );
    req.files = result.writes;
    req.dirs = result.mkdirs;
    let ok = run(req.clone());
    assert_eq!(ok.status, 0, "{}", String::from_utf8_lossy(&ok.stderr));
    assert_eq!(
        String::from_utf8_lossy(&ok.stdout),
        format!(
            "{site}/pandas/__init__.py {site}/numpy/__init__.py\n0.1.0+wagent.1 0.1.0+wagent.1\n24 11.0\n"
        )
    );
    let dep = format!("{site}/numpy/__init__.py");
    req.files.get_mut(&dep).unwrap().data = b"__version__ = '0'".to_vec();
    let bad = run(req.clone());
    assert_eq!(bad.status, 1);
    assert!(String::from_utf8_lossy(&bad.stderr).contains("ImportError"));
    req.files.get_mut(&dep).unwrap().mode = 0;
    let denied = run(req);
    assert!(String::from_utf8_lossy(&denied.stderr).contains("PermissionError"));
}

#[test]
fn offline_science_honours_requested_source_pin_limits_and_cancellation() {
    for argv in [
        &["pip", "install", "pandas==99"][..],
        &["pip3", "install", "-f", "empty", "numpy"],
        &["python3", "-mpip", "install", "pandas-2-py3-none-any.whl"],
    ] {
        let r = run(input(argv, &[]));
        assert_ne!(r.status, 0);
        assert!(r.writes.is_empty() && r.mkdirs.is_empty());
    }
    let req = input(
        &[
            "python3",
            "-m",
            "pip",
            "install",
            "--no-index",
            "--quiet",
            "--target",
            "lib",
            "pandas",
        ],
        &[],
    );
    let r = run(req.clone());
    assert_eq!(r.status, 0);
    assert!(r.stdout.is_empty());
    assert!(r.writes.contains_key("/work/lib/numpy/__init__.py"));
    let mut occupied = req.clone();
    occupied.files.insert(
        "/work/lib/pandas/__init__.py".into(),
        NativeFile {
            mode: 0o644,
            data: b"raise RuntimeError".to_vec(),
        },
    );
    let r = run(occupied);
    assert_eq!(r.status, 1);
    assert!(r.writes.is_empty() && r.mkdirs.is_empty());
    let polls = core::cell::Cell::new(0);
    let cancel = || {
        polls.set(polls.get() + 1);
        polls.get() >= 4
    };
    let r = invoke_native(
        req,
        Context {
            cancelled: &cancel,
            ..Context::default()
        },
    )
    .unwrap();
    assert_eq!(r.status, 130);
    assert!(r.writes.is_empty() && r.mkdirs.is_empty());
    let solo = run(input(&["pip3", "install", "--no-deps", "pandas"], &[]));
    assert_eq!(solo.status, 0);
    assert!(!solo.writes.keys().any(|k| k.contains("/numpy")));
    let mut check = input(&["python", "-c", "import pandas"], &[]);
    check.files = solo.writes;
    let bad = run(check);
    assert_eq!(bad.status, 1);
    assert!(String::from_utf8_lossy(&bad.stderr).contains("ImportError"));
}

#[test]
fn subprocess_vector_and_streams() {
    let r = run(input(
        &[
            "python3",
            "-c",
            r#"
import subprocess as sp, sys
sp.run(['printf','<%s>','',sys.argv[1],'-n'],check=True)
r=sp.run(args=('/bin/echo','-n','a b','λ'),capture_output=True,text=True)
assert isinstance(r,sp.CompletedProcess)
print(r.returncode,r.stdout,r.stderr=='',r.args[0],r.check_returncode())
print(sp.run(['cat'], input=b'abc', stdout=sp.PIPE).stdout==b'abc')
print(sp.run(['pwd'], capture_output=True, text=True).stdout.strip())
"#,
            "λ *;$(exit 7)",
        ],
        &[],
    ));
    assert_eq!(r.status, 0, "{}", String::from_utf8_lossy(&r.stderr));
    assert_eq!(
        r.stdout,
        "<><λ *;$(exit 7)><-n>0 a b λ True /bin/echo None\nTrue\n/work\n".as_bytes()
    );
    assert!(r.writes.is_empty());
}

#[test]
fn subprocess_failure_and_missing_are_distinct() {
    let r = run(input(
        &[
            "python",
            "-c",
            r#"
from subprocess import run, CalledProcessError
import subprocess as sp
r=run(['false'])
print(r.returncode,r.stdout,r.stderr)
try:
    r.check_returncode()
except CalledProcessError as e:
    print(e.returncode,e.cmd[0])
try:
    run(['printf','%d','bad'],check=True,capture_output=True,text=True)
except sp.CalledProcessError as e:
    assert isinstance(e,sp.CalledProcessError)
    print(e.returncode,e.output=='',e.stderr.strip())
for cmd in ['does-not-exist','echo hello','/work/true']:
    try: run([cmd])
    except FileNotFoundError: print('missing')
"#,
        ],
        &[],
    ));
    assert_eq!(r.status, 0, "{}", String::from_utf8_lossy(&r.stderr));
    assert_eq!(
        r.stdout,
        b"1 None None\n1 false\n1 True invalid integer\nmissing\nmissing\nmissing\n"
    );
    let r = run(input(
        &[
            "python",
            "-c",
            "import subprocess; subprocess.run(['false'],check=True); print('continued')",
        ],
        &[],
    ));
    assert_eq!(r.status, 1);
    assert!(r.stdout.is_empty());
    assert!(r.stderr.starts_with(b"subprocess.CalledProcessError:"));
}

#[test]
fn subprocess_nested_dispatch_and_parent_state() {
    let r = run(input(
        &[
            "python",
            "-c",
            r#"
import sys,subprocess
print('before')
p=subprocess.run([sys.executable,'child.py','child arg'],capture_output=True,text=True)
print(p.returncode,p.stdout,p.stderr.strip(),sys.argv[1],open('new').read())
"#,
            "parent arg",
        ],
        &[(
            "/work/child.py",
            r#"
import subprocess,sys
subprocess.run(['echo','-n',sys.argv[1]],check=True)
print('warning',file=sys.stderr)
open('new','w').write('saved')
sys.exit(7)
"#,
        )],
    ));
    assert_eq!(r.status, 0, "{}", String::from_utf8_lossy(&r.stderr));
    assert_eq!(r.stdout, b"before\n7 child arg warning parent arg saved\n");
    assert_eq!(r.writes["/work/new"].data, b"saved");
}

#[test]
fn subprocess_rejects_invalid_inputs_before_launch() {
    for (args, expected) in [
        ("[]", "IndexError"),
        ("['true',3]", "TypeError"),
        ("['true','x\\x00y']", "ValueError"),
        ("['true'],shell=True", "NotImplementedError"),
        ("['true'],capture_output=True,stdout=sp.PIPE", "ValueError"),
        ("['true'],input='x'", "TypeError"),
        ("['true']*1025", "MemoryError"),
    ] {
        let src = format!("import subprocess as sp; sp.run({args})");
        let r = run(input(&["python", "-c", &src], &[]));
        assert_eq!(r.status, 1, "{src}");
        assert!(
            r.stderr.starts_with(expected.as_bytes()),
            "{src} {}",
            String::from_utf8_lossy(&r.stderr)
        );
    }
}

#[test]
fn subprocess_cancel_does_not_return_a_child_status() {
    let n = core::cell::Cell::new(0);
    let cancel = || {
        n.set(n.get() + 1);
        n.get() > 200
    };
    let r=invoke_native(input(&["python","-c",r#"import subprocess; subprocess.run(['python','-c','while True: pass']); print('continued')"#],&[]),Context{cancelled:&cancel,..Default::default()}).unwrap();
    assert!(n.get() > 200);
    assert_eq!(r.status, 130, "{}", String::from_utf8_lossy(&r.stderr));
    assert_eq!(r.stderr, b"KeyboardInterrupt\n");
    assert!(r.stdout.is_empty());
}
