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
