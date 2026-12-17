use super::*;
use serde_json::json;
fn run(a: &[&str], stdin: &[u8], files: &[(&str, u16, &[u8])]) -> Reply {
    let mut req = json!({"v":1,"cwd":"/work","argv":a,"stdin_b64":B64.encode(stdin),"files":{}});
    for (p, mode, b) in files {
        req["files"][*p] = json!({"mode":mode,"data_b64":B64.encode(b)})
    }
    serde_json::from_slice(&invoke(&serde_json::to_vec(&req).unwrap()).unwrap()).unwrap()
}
fn out(r: Reply) -> Vec<u8> {
    assert_eq!(
        r.status,
        0,
        "{:?}",
        String::from_utf8_lossy(&decode(&r.stderr_b64).unwrap())
    );
    decode(&r.stdout_b64).unwrap()
}
fn pipe(a: &[&str], b: &[u8]) -> Vec<u8> {
    out(run(a, b, &[]))
}
#[test]
fn ownership_and_bad_inputs() {
    assert!(invoke(br#"{"v":1,"cwd":"/","argv":["unknown"]}"#).is_none());
    for b in [
        b"{}".as_slice(),
        br#"{"v":1,"cwd":"/","argv":["wc"],"stdin_b64":"YQ"}"#,
        br#"{"v":1,"cwd":"/","argv":["head","../secret"],"dirs":{"/":0}}"#,
    ] {
        let reply: Reply = serde_json::from_slice(&invoke(b).unwrap()).unwrap();
        assert_ne!(reply.status, 0);
        assert!(!reply.stderr_b64.is_empty());
    }
}
#[test]
fn transformed_pipeline() {
    for n in [2, 5, 11] {
        let text = format!("note off\nerr {n}\nerr 1\nerr {n}\nend");
        let mut bytes = text.into_bytes();
        for argv in [
            &["grep", "-E", "^err [0-9]+$"][..],
            &["cut", "-d", " ", "-f2"],
            &["sort", "-nr"],
            &["uniq", "-c"],
            &["head", "-1"],
        ] {
            bytes = pipe(argv, &bytes)
        }
        assert_eq!(bytes, format!("      2 {n}\n").as_bytes())
    }
}
#[test]
fn no_match_error_and_filename() {
    let f = [
        ("/work/a", 0o444, b"one\nTwo\n".as_slice()),
        ("/work/b", 0o400, b"Two"),
    ];
    assert_eq!(
        out(run(&["grep", "-n", r"one\|Two", "a", "b"], b"", &f)),
        b"a:1:one\na:2:Two\nb:1:Two\n"
    );
    assert_eq!(pipe(&["rg", "-n", "a|ab", "-"], b"xx\nabc"), b"2:abc\n");
    assert_eq!(run(&["grep", "x"], b"", &[]).status, 1);
    assert_eq!(run(&["grep", "["], b"", &[]).status, 2);
    assert_eq!(run(&["grep", "x", "missing"], b"", &[]).status, 2);
}
#[test]
fn sed_range_and_edit() {
    assert_eq!(pipe(&["sed", "-n", "2,$p"], b"x\ny\nz"), b"y\nz");
    assert_eq!(
        pipe(&["sed", "-E", r"s/([a-z]+)([0-9]+)/\2=\1/g"], b"foo3 x7\n"),
        b"3=foo 7=x\n"
    );
    let cmd = ["sed", "-i", r"1s|old|new|;s/\r$//", "a"];
    let edit = run(&cmd, b"", &[("/work/a", 0o750, b"old\r\nold\r\n")]);
    assert_eq!(edit.status, 0);
    assert_eq!(edit.writes["/work/a"].mode, 0o750);
    assert_eq!(
        decode(&edit.writes["/work/a"].data_b64).unwrap(),
        b"new\nold\n"
    );
    for m in [0o400, 0o000] {
        let denied = run(&cmd, b"", &[("/work/a", m, b"old")]);
        assert!(denied.writes.is_empty());
        assert_ne!(denied.status, 0)
    }
}
#[test]
fn bytes_and_partial_lines() {
    assert_eq!(pipe(&["tail", "-n", "+2"], b"a\nb\nc"), b"b\nc");
    assert_eq!(pipe(&["wc", "-l"], b"a\nb\nc"), b"2\n");
    assert_eq!(pipe(&["head", "-c2"], b"\xff\x00abc"), b"\xff\x00");
    assert_eq!(pipe(&["tr", "-ds", "[:digit:]", " "], b"1a  2b"), b"a b");
    assert_eq!(
        pipe(&["sort", "-t,", "-k2,2n"], b"q,22\nr,-1\np,3"),
        b"r,-1\np,3\nq,22\n"
    );
}

#[test]
fn jq_changes_with_input_and_filter() {
    let input = br#"[{"n":4,"p":"b-q"},{"n":1},{"n":3,"p":"a-z"}]"#;
    assert_eq!(pipe(&["jq","--indent","2",r#"[.[] | select(.n > 1) | {n, first:(.p | split("-")[0])}] | sort_by(.n)"#],input),b"[\n  {\n    \"n\": 3,\n    \"first\": \"a\"\n  },\n  {\n    \"n\": 4,\n    \"first\": \"b\"\n  }\n]\n");
    assert_eq!(
        pipe(
            &[
                "jq",
                "--argjson",
                "min",
                "3",
                "-c",
                "map(select(.n>$min))|map(.n)"
            ],
            input
        ),
        b"[4]\n"
    );
    assert_eq!(
        pipe(&["jq", "-s", "map(.n)|add"], b"{\"n\":6}\n{\"n\":3}"),
        b"9\n"
    );
    for (filter, data, status) in [
        (".missing", b"{}".as_slice(), 1),
        ("empty", b"{}", 4),
        (".f", b"0", 5),
        ("(", b"{}", 3),
        (".", b"{", 4),
    ] {
        assert_eq!(run(&["jq", "-e", filter], data, &[]).status, status)
    }
}
#[test]
fn binary_codecs_validate_crc_and_file_effects() {
    let src = (0..=255).cycle().take(10007).collect::<Vec<u8>>();
    let encoded = pipe(&["base64", "-w", "20"], &src);
    assert_eq!(pipe(&["base64", "-d"], &encoded), src);
    assert_eq!(run(&["base64", "-d"], b"!!!", &[]).status, 1);
    let mut gz = codec::gzip(&src, 6).unwrap();
    gz.extend(codec::gzip(b"tail", 1).unwrap());
    let mut all = src;
    all.extend(b"tail");
    assert_eq!(codec::gunzip(&gz).unwrap(), all);
    let f = run(&["gzip", "-d", "a.gz"], b"", &[("/work/a.gz", 0o600, &gz)]);
    assert_eq!(f.status, 0);
    assert_eq!(decode(&f.writes["/work/a"].data_b64).unwrap(), all);
    assert_eq!(f.removes, ["/work/a.gz"]);
    let idx = gz.len() - 8;
    gz[idx] ^= 1;
    let f = run(&["gzip", "-d", "a.gz"], b"", &[("/work/a.gz", 0o600, &gz)]);
    assert_eq!(f.status, 1);
    assert!(f.writes.is_empty() && f.removes.is_empty());
}
#[test]
fn csv_quoted_records() {
    let csv = b"id,comment,shift\r\n17,\"ok,\n\"\"done\"\"\",3\r\n18,,4";
    assert_eq!(
        pipe(&["csvcut", "-c", "comment,1"], csv),
        b"comment,id\n\"ok,\n\"\"done\"\"\",17\n,18\n"
    );
    assert_eq!(pipe(&["csvjson"],csv),b"[{\"id\": \"17\", \"comment\": \"ok,\\n\\\"done\\\"\", \"shift\": \"3\"}, {\"id\": \"18\", \"comment\": \"\", \"shift\": \"4\"}]\n");
    assert_ne!(run(&["csvcut", "-c", "absent"], csv, &[]).status, 0)
}
