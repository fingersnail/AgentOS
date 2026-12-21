use super::*;

fn request(code: &str) -> NativeRequest {
    NativeRequest {
        v: 1,
        cwd: "/work".into(),
        argv: vec!["python3".into(), "-c".into(), code.into()],
        ..Default::default()
    }
}

fn observed(req: NativeRequest) -> (NativeResponse, Vec<Json>) {
    let context = || Context {
        pid: core::num::NonZeroU32::new(43),
        ..Default::default()
    };
    let plain = invoke_native(req.clone(), context()).unwrap();
    let mut raw = vec![];
    let result = invoke_native_with_audit(req, context(), &mut |frame| {
        assert_eq!(frame.last(), Some(&b'\n'));
        assert!(!frame[..frame.len() - 1].contains(&b'\n'));
        raw.extend_from_slice(frame);
        true
    })
    .unwrap();
    assert_eq!(result, plain);
    let mut lines = raw.split_inclusive(|&b| b == b'\n').collect::<Vec<_>>();
    let seal: Json = serde_json::from_slice(lines.pop().unwrap()).unwrap();
    let content = lines.concat();
    assert_eq!(
        seal,
        json!(["seal", lines.len(), content.len(), sha(&content), null])
    );
    let mut stack = vec![json!(0)];
    let mut events = vec![];
    for line in lines {
        let e: Json = serde_json::from_slice(line).unwrap();
        assert_eq!(e[0], events.len() + 1);
        assert_eq!(&e[2], stack.last().unwrap());
        match e[3].as_str().unwrap() {
            "call" => stack.push(e[0].clone()),
            "return" | "raise" => {
                stack.pop().unwrap();
            }
            _ => {}
        }
        events.push(e);
    }
    assert_eq!(stack, [json!(0)]);
    assert_eq!(events[0][3], "begin");
    assert_eq!(events[0][4][1], 43);
    assert_eq!(events.last().unwrap()[3], "end");
    assert_eq!(events.last().unwrap()[4][2], sha(&result.stdout));
    assert_eq!(events.last().unwrap()[4][3], sha(&result.stderr));
    (result, events)
}

#[test]
fn nested_source_boundaries_calls_arguments_and_exceptions() {
    let module = b"import numpy as n\ndef f(x):\n return n.array(x).reshape(-1,2)\n";
    let mut req = request("import helper\nhelper.f([3,5,8])");
    req.files.insert(
        "/work/helper.py".into(),
        NativeFile {
            mode: 0o644,
            data: module.to_vec(),
        },
    );
    let (r, e) = observed(req);
    assert_eq!(r.status, 1);
    let src = e
        .iter()
        .find(|x| x[3] == "source" && x[4][0] == "file")
        .unwrap();
    assert_eq!(src[4][3], sha(module));
    assert!(
        e.iter()
            .any(|x| x[3] == "initialize" && x[4][0] == "helper" && x[4][1] == src[0])
    );
    let outer = e
        .iter()
        .find(|x| x[3] == "call" && x[4][0][0] == "function")
        .unwrap();
    let call = e
        .iter()
        .find(|x| x[3] == "call" && x[4][0][1] == "numpy.array")
        .unwrap();
    assert_eq!(call[1], json!([3, 8]));
    assert_eq!(call[2], outer[0]);
    assert_eq!(
        call[4][1][0][2],
        json!([["int", 3], ["int", 5], ["int", 8]])
    );
    let unit = e[..call[0].as_u64().unwrap() as usize]
        .iter()
        .rev()
        .find(|x| x[3] == "unit")
        .unwrap();
    assert_eq!(unit[4], src[0]);
    let raises = e.iter().filter(|x| x[3] == "raise").collect::<Vec<_>>();
    assert_eq!(raises.len(), 2);
    assert_eq!(raises[1][2], outer[0]);
    assert_eq!(raises[0][4], raises[1][4]);
    assert_eq!(raises[0][4][0], "exception");
    assert_eq!(raises[0][4][1], "ValueError");
}

#[test]
fn typed_arrays_indices_kwargs_and_unmodified_release() {
    let (r, e) = observed(request(
        "import numpy as m\nprint(m.__version__)\ny,x=m.ogrid[:2,:3]\nprint('δ',f'{len([9])}',end='!')",
    ));
    assert_eq!(r.stdout, "native-subset\nδ 1!".as_bytes());
    assert!(
        e.iter()
            .any(|x| x[3] == "module" && x[4] == json!(["numpy", "image", null, "native-subset"]))
    );
    let axes = e.iter().find(|x| x[3] == "index").unwrap();
    assert_eq!(axes[1], json!([3, 4]));
    assert_eq!(axes[4][0], json!(["OGridClass"]));
    assert_eq!(axes[4][2][0], "tuple");
    assert!(
        e.iter()
            .any(|x| x[3] == "attr" && x[4][1] == "ogrid" && x[4][2] == axes[4][0])
    );
    assert!(
        e.iter()
            .any(|x| x[3] == "slice" && x[4] == json!([null, 3, null]))
    );
    assert_eq!(axes[4][1][2][1], json!(["slice", null, 3, null]));
    let v = &axes[4][2][2][0][2];
    let bytes = [0i64, 1].map(i64::to_le_bytes).concat();
    assert_eq!(*v, json!(["ndarray", "int64", [2, 1], "le", sha(&bytes)]));
    let len = e
        .iter()
        .find(|x| x[3] == "call" && x[4][0][1] == "len")
        .unwrap();
    assert_eq!(len[1], json!([4, "print('δ',f'{".len()]));
    assert!(
        e.iter()
            .any(|x| x[3] == "call" && x[4][2]["end"] == json!(["str", 1, sha(b"!")]))
    );
}

#[test]
fn iteration_keeps_identity_across_aliases_production_and_consumption() {
    for order in ["2,5,3,2", "3,2,5,2"] {
        let code = format!(
            "s={{{order}}}\nt=s\nout=[]\nfor a in t:\n if a==2: continue\n out.append((a,a+1))\nfor pair in out:\n print(pair)\n"
        );
        let (r, e) = observed(request(&code));
        assert_eq!(r.status, 0);
        let set = &e.iter().find(|x| x[3] == "create").unwrap()[4][1];
        assert_eq!(
            e.iter()
                .filter(|x| x[3] == "bind" && &x[4][1] == set)
                .count(),
            2
        );
        assert_eq!(
            e.iter()
                .filter(|x| x[3] == "insert" && x[4][2] == false)
                .count(),
            1
        );
        let it = e
            .iter()
            .find(|x| x[3] == "iter" && &x[4][1] == set)
            .unwrap();
        assert_eq!(it[1], json!([4, 0]));
        assert_eq!(
            e.iter()
                .filter(|x| x[3] == "body" && x[4][0] == it[0])
                .count(),
            3
        );
        let produced = e
            .iter()
            .filter(|x| x[3] == "append")
            .map(|x| &x[4][2])
            .collect::<Vec<_>>();
        let consume = e
            .iter()
            .find(|x| x[3] == "iter" && x[4][0] == "list")
            .unwrap();
        let consumed = e
            .iter()
            .filter(|x| x[3] == "yield" && x[4][0] == consume[0])
            .map(|x| &x[4][1])
            .collect::<Vec<_>>();
        assert_eq!(produced, consumed);
        assert_eq!(produced.len(), 2);
        assert_eq!(e.iter().filter(|x| x[3] == "stdout").count(), 2);
    }
}

#[test]
fn breaks_mutation_and_staged_results_are_observed_in_place() {
    let (r, e) = observed(request(
        "a=[1]\nfor x in a:\n if x==1: a.append(8)\n else: break\nopen('data','w').write(str(x))",
    ));
    assert_eq!(r.writes["/work/data"].data, b"8");
    assert!(
        e.iter()
            .any(|x| x[3] == "yield" && x[4][1] == json!(["int", 8]))
    );
    assert!(e.iter().any(|x| x[3] == "body" && x[4][1] == "break"));
    assert!(!e.iter().any(|x| x[3] == "exhaust"));
    assert!(e.iter().any(|x| x[3] == "write" && x[4][3] == sha(b"8")));
}

#[test]
fn dropped_frames_unsupported_values_and_cancellation_are_explicit() {
    for (code, loss) in [
        ("print(3)", "sink"),
        ("s=[]\ns.append(s)\nprint(len(s))", "value"),
    ] {
        let req = request(code);
        let plain = invoke_native(req.clone(), Context::default()).unwrap();
        let mut last = Json::Null;
        let r = invoke_native_with_audit(req, Context::default(), &mut |frame| {
            last = serde_json::from_slice(frame).unwrap();
            loss != "sink" || last[3] != "call"
        })
        .unwrap();
        assert_eq!(plain, r);
        assert_eq!(last[0], "seal");
        assert_eq!(last[4], loss);
    }
    let mut e = vec![];
    let r = invoke_native_with_audit(
        request("print(5)"),
        Context {
            cancelled: &|| true,
            ..Default::default()
        },
        &mut |f| {
            e.push(serde_json::from_slice::<Json>(f).unwrap());
            true
        },
    )
    .unwrap();
    assert_eq!(r.status, 130);
    assert_eq!(e[e.len() - 2][4][0], 130);
    assert!(e.last().unwrap()[4].is_null());
}

#[test]
fn parse_failure_commits_raw_source_and_never_runs_the_body() {
    let mut req = request("");
    req.argv.truncate(1);
    req.stdin = vec![255, b'\n'];
    let (r, e) = observed(req);
    assert_eq!(r.status, 1);
    assert_eq!(e[1][4][3], sha(&[255, b'\n']));
    assert_eq!(e[2][3], "parse_error");
    assert!(!e.iter().any(|x| x[3] == "call"));
}

#[test]
fn mutable_receivers_are_read_at_call_entry_without_replaying_operations() {
    let (r, e) = observed(request(
        "import hashlib\nh=hashlib.sha256(b'first')\nh.update(b'second')\nprint(h.hexdigest())",
    ));
    assert_eq!(r.stdout, format!("{}\n", sha(b"firstsecond")).as_bytes());
    let calls: Vec<_> = e
        .iter()
        .filter(|x| x[3] == "call" && x[4][0][0] == "method")
        .map(|x| &x[4][0][2])
        .collect();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0][1], calls[1][1]);
    assert_eq!(calls[0][3], sha(b"first"));
    assert_eq!(calls[1][3], sha(b"firstsecond"));
}

#[test]
fn missing_import_and_dead_calls_are_distinct() {
    let (r, e) = observed(request("if False:\n import numpy\nimport no_such_module"));
    assert_eq!(r.status, 1);
    let modules: Vec<_> = e.iter().filter(|x| x[3] == "module").collect();
    assert_eq!(modules.len(), 1);
    assert_eq!(modules[0][4][1], "absent");
    assert!(
        e.iter()
            .any(|x| x[3] == "exception" && x[4][1] == "ModuleNotFoundError")
    );
}

#[test]
fn exceeding_diagnostic_capacity_cannot_truncate_the_program() {
    let req = request("for k in range(34000):\n len('x')\nprint(k)");
    let mut last = vec![];
    let r = invoke_native_with_audit(req, Context::default(), &mut |frame| {
        last.clear();
        last.extend_from_slice(frame);
        true
    })
    .unwrap();
    assert_eq!(r.stdout, b"33999\n");
    let seal: Json = serde_json::from_slice(&last).unwrap();
    assert_eq!(seal[0], "seal");
    assert_eq!(seal[4], "limit");
}

#[test]
fn generated_guards_and_elif_sites_do_not_impersonate_conditions() {
    let (r, e) = observed(request(
        "a=3\nif a==2:\n print(7)\nelif a==3:\n if True: print(8)\n",
    ));
    assert_eq!(r.stdout, b"8\n");
    let branches = e
        .iter()
        .filter(|x| x[3] == "branches")
        .flat_map(|x| x[4].as_array().unwrap())
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(
        Json::Array(branches),
        json!([
            [2, 0, "suite", true],
            [2, 0, "if", false],
            [4, 0, "if", true],
            [5, 1, "suite", true],
            [5, 1, "if", true]
        ])
    );
}

#[test]
fn arrays_retain_result_types_and_index_inputs_in_the_stream() {
    let (r, e) = observed(request(
        r#"import numpy as n
s,t=n.ogrid[1:4:1,7:3:-1]
a=(s-2)**2+(t-5)**2<=1
b=n.array([1,2,3,4]).reshape(2,2)
print(n.sum(a),a[a].sum(),b.sum(),n.array([2.,-0.5]).sum())
"#,
    ));
    assert_eq!(r.stdout, b"5 5 10 1.5\n");
    let grid = e
        .iter()
        .find(|f| f[3] == "index" && f[4][0][0] == "OGridClass")
        .unwrap();
    assert_eq!(
        grid[4][1][2],
        json!([["slice", 1, 4, 1], ["slice", 7, 3, -1]])
    );
    let scalars = e
        .iter()
        .filter(|f| f[3] == "return" && f[4][0] == "scalar")
        .map(|f| &f[4])
        .collect::<Vec<_>>();
    assert_eq!(scalars.len(), 4);
    for (s, v) in scalars.iter().zip([5i64, 5, 10]) {
        assert_eq!(
            **s,
            json!(["scalar", "int64", [], "le", sha(&v.to_le_bytes())])
        );
    }
    assert_eq!(
        *scalars[3],
        json!(["scalar", "float64", [], "le", sha(&1.5f64.to_le_bytes())])
    );
    let matrix = e
        .iter()
        .find(|f| f[3] == "return" && f[4][0] == "ndarray" && f[4][2] == json!([2, 2]))
        .unwrap();
    assert_eq!(matrix[4][1], "int64");
    assert_eq!(
        matrix[4][4],
        sha(&[1i64, 2, 3, 4].map(i64::to_le_bytes).concat())
    );
}
