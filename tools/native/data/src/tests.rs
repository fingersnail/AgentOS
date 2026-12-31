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
fn sed_replacement_denial_preserves_the_v1_file_error() {
    let mut req = request(&["sed", "-i", "s/old/new/", "x"], vec![]);
    req.files.insert(
        "/work/x".into(),
        NativeFile {
            mode: 0o640,
            data: b"old\n".to_vec(),
        },
    );
    req.dirs.insert("/work".into(), 0o555);
    let reply = invoke_native(req, Default::default()).unwrap();
    assert_eq!(reply, failure(2, "sed: /work: Permission denied"));
}

#[test]
fn sed_stages_the_backup_and_replacement_together() {
    let edit = ["sed", "-i.bak", "s/a/b/", "x"];
    for (mode, backup_mode) in [(0o400, 0o600), (0o600, 0o400)] {
        let r = run(
            &edit,
            b"",
            &[
                ("/work/x", mode, b"a"),
                ("/work/x.bak", backup_mode, b"keep"),
            ],
        );
        assert!(r.writes.is_empty() && r.removes.is_empty());
        assert_eq!(r.status, 2);
    }
    let exact = vec![b'a'; LIMIT / 2];
    let ok = run(&edit, b"", &[("/work/x", 0o640, &exact)]);
    assert_eq!(ok.status, 0);
    assert_eq!(decode(&ok.writes["/work/x.bak"].data_b64).unwrap(), exact);
    assert_eq!(decode(&ok.writes["/work/x"].data_b64).unwrap()[0], b'b');
    let over = run(
        &["sed", "-i.bak", "s/a/bb/", "x"],
        b"",
        &[("/work/x", 0o640, &exact)],
    );
    assert_eq!(over.status, 2);
    assert!(over.writes.is_empty() && over.removes.is_empty());
    assert_eq!(decode(&over.stderr_b64).unwrap(), b"sed: write limit\n");
}

#[test]
fn sed_failed_edit_keeps_only_previously_completed_operands() {
    let r = run(
        &["sed", "-i.save", "s/a/b/", "a", "b", "c"],
        b"",
        &[
            ("/work/a", 0o640, b"a"),
            ("/work/b", 0o400, b"a"),
            ("/work/c", 0o600, b"a"),
        ],
    );
    assert_eq!(r.status, 2);
    assert_eq!(decode(&r.stderr_b64).unwrap(), b"sed: b: Permission denied\n");
    assert_eq!(r.writes.len(), 2);
    assert_eq!(decode(&r.writes["/work/a"].data_b64).unwrap(), b"b");
    assert_eq!(decode(&r.writes["/work/a.save"].data_b64).unwrap(), b"a");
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
fn independent_operands_survive_open_errors() {
    let files = [
        ("/work/a", 0o600, &b"m:1\nx:2\n"[..]),
        ("/work/b", 0o600, &b"u:7\nv:5\n"[..]),
        ("/work/denied", 0o200, &b"secret\n"[..]),
    ];
    for (args, expected) in [
        (&["head", "-n1"][..], "==> b <==\nu:7\n\n==> a <==\nm:1\n"),
        (&["tail", "-n1"], "==> b <==\nv:5\n\n==> a <==\nx:2\n"),
        (&["wc", "-l"], " 2 b\n 2 a\n 4 total\n"),
        (&["cut", "-d:", "-f2"], "7\n5\n1\n2\n"),
    ] {
        let mut argv = args.to_vec();
        argv.extend(["missing", "b", "denied", "a"]);
        let r = run(&argv, b"", &files);
        assert_eq!(r.status, 1);
        assert_eq!(decode(&r.stdout_b64).unwrap(), expected.as_bytes());
        let errors = String::from_utf8(decode(&r.stderr_b64).unwrap()).unwrap();
        let mut messages = errors.lines();
        assert!(messages.next().unwrap().contains("missing"));
        assert!(messages.next().unwrap().contains("Permission denied"));
        assert!(messages.next().is_none());
        assert!(r.writes.is_empty() && r.removes.is_empty());
    }
    let r = run(&["wc", "-l", "missing", "denied"], b"", &files);
    assert_eq!(r.status, 1);
    assert_eq!(decode(&r.stdout_b64).unwrap(), b"0 total\n");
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

#[test]
fn sql_carrier_interleaving() {
    extern crate std;
    // A process-wide stack address makes a shallow query fail when the next
    // invocation moves to a different carrier. Each connection is independent.
    let start = std::sync::Barrier::new(4);
    std::thread::scope(|s| {
        for n in 1..=4 {
            let ready = &start;
            s.spawn(move || {
                ready.wait();
                for i in 1..=4 {
                    let q = format!("WITH t(v) AS (VALUES ({n}),({i})) SELECT sum(v) FROM t;");
                    assert_eq!(
                        pipe(&["sqlite3", ":memory:", &q], b""),
                        format!("{}\n", n + i).as_bytes()
                    );
                }
            });
        }
    });
}

#[test]
fn sql_shell_introspection() {
    let s = "CREATE TABLE Four(x); CREATE TABLE t(n); CREATE TABLE se(y); CREATE INDEX abc ON t(n);CREATE INDEX j ON Four(x);";
    for (cmd, expected) in [
        (".tables", "Four  se    t   \n"),
        (".indexes", "abc  j  \n"),
        (
            ".schema fo*",
            "CREATE TABLE Four(x);\nCREATE INDEX j ON Four(x);\n",
        ),
        (
            ".schema main.Four",
            "CREATE TABLE Four(x);\nCREATE INDEX j ON Four(x);\n",
        ),
    ] {
        assert_eq!(
            pipe(&["sqlite3", ":memory:", s, cmd], b""),
            expected.as_bytes(),
            "{cmd}"
        );
    }
}
#[test]
fn sql_cross_invocation_window_and_transaction() {
    let create = "CREATE TABLE scores(k TEXT,b INTEGER); CREATE INDEX idx ON scores(k,b);INSERT INTO scores VALUES('x',17),('x',8),('z',2);";
    let r = run(&["sqlite3", "state", create], b"", &[]);
    assert_eq!(r.status, 0);
    let bytes = decode(&r.writes["/work/state"].data_b64).unwrap();
    assert!(bytes.starts_with(b"SQLite format 3\0"));
    let files = [("/work/state", 0o644, bytes.as_slice())];
    let query = "WITH ranked AS (SELECT k,b, row_number() OVER(PARTITION BY k ORDER BY b DESC) AS n FROM scores) SELECT k,b FROM ranked WHERE n=1 ORDER BY k;";
    assert_eq!(
        out(run(&["sqlite3", "state", query], b"", &files)),
        b"x|17\nz|2\n"
    );
    assert_eq!(
        out(run(&["sqlite3", "state", ".indexes scores"], b"", &files)),
        b"idx\n"
    );
    let plan = out(run(
        &[
            "sqlite3",
            "state",
            "EXPLAIN QUERY PLAN SELECT b FROM scores WHERE k='x'",
        ],
        b"",
        &files,
    ));
    assert!(core::str::from_utf8(&plan).unwrap().contains("idx"));
    let sql=b"UPDATE scores SET b=21 WHERE b=17;BEGIN;DELETE FROM scores;ROLLBACK;\nSELECT SUM(b) FROM scores;\n";
    let r = run(&["sqlite3", "state"], sql, &files);
    assert_eq!(decode(&r.stdout_b64).unwrap(), b"31\n");
    let saved = decode(&r.writes["/work/state"].data_b64).unwrap();
    let files = [("/work/state", 0o444, saved.as_slice())];
    assert_eq!(
        out(run(
            &["sqlite3", "state", "SELECT sum(b) FROM scores;"],
            b"",
            &files
        )),
        b"31\n"
    );
    let r = run(&["sqlite3", "state", "drop table scores"], b"", &files);
    assert_ne!(r.status, 0);
    assert!(r.writes.is_empty());
    assert_ne!(
        run(&["sqlite3", "state", "PRAGMA user_version=4"], b"", &files).status,
        0
    );
    assert_eq!(
        out(run(
            &[
                "sqlite3",
                "state",
                "BEGIN;SELECT count(*) FROM scores;COMMIT;"
            ],
            b"",
            &files
        )),
        b"3\n"
    );
}
#[test]
fn sql_script_and_errors() {
    let r = run(
        &["sqlite3", "-header", ":memory:", ".read q"],
        b"",
        &[("/work/q", 0o400, b"select 'xy;z' as s, 11 as n;")],
    );
    assert_eq!(out(r), b"s|n\nxy;z|11\n");
    for s in [
        "select * from nowhere",
        ".shell ls",
        ".read missing",
        "attach 'another' as t",
        "vacuum into 'another'",
        "invalid",
    ] {
        let r = run(&["sqlite3", ":memory:", s], b"", &[]);
        assert_ne!(r.status, 0);
        assert!(r.writes.is_empty())
    }
    let r = run(
        &["sqlite3", "bad", "SELECT * FROM t"],
        b"",
        &[("/work/bad", 0o644, b"broken")],
    );
    assert_ne!(r.status, 0);
    assert!(r.writes.is_empty())
}
#[test]
fn sql_snapshot_does_not_copy_the_payload() {
    use alloc::rc::Rc;
    use core::cell::Cell;
    struct Source {
        bytes: Vec<u8>,
        read: Cell<usize>,
    }
    impl sql::Pages for Source {
        fn size(&self) -> u64 {
            self.bytes.len() as u64
        }
        fn read_exact_at(&self, o: u64, d: &mut [u8]) -> Result<()> {
            self.read.set(self.read.get() + d.len());
            d.copy_from_slice(&self.bytes[o as usize..][..d.len()]);
            Ok(())
        }
    }
    let mut db = sql::Connection::open_memory().unwrap();
    db.execute_batch(
        "CREATE TABLE t(k INTEGER PRIMARY KEY, p BLOB);CREATE INDEX ix ON t(k);INSERT INTO t VALUES(17,zeroblob(1050000));",
    )
    .unwrap();
    let src = Rc::new(Source {
        bytes: db.serialize().unwrap(),
        read: Cell::new(0),
    });
    assert!(src.bytes.len() > LIMIT);
    let mut snapshot = sql::open_snapshot(src.clone()).unwrap();
    assert_eq!(
        snapshot.query("SELECT k FROM t").unwrap().rows[0][0],
        sql::Value::Integer(17)
    );
    assert!(src.read.get() < src.bytes.len() / 4);
    assert!(snapshot.execute("DELETE FROM t").is_err());
    let mut req: Request = serde_json::from_value(
        json!({"v":1,"cwd":"/work","argv":["sqlite3","state",".read q"],"files":{
          "/work/q":{"mode":384,"data_b64":B64.encode("SELECT k FROM t;")}
        }}),
    )
    .unwrap();
    let run = |r: &Request, path: &str, mode| sql::execute_snapshot(r, path, mode, src.clone());
    let bytes = src.read.get();
    assert_eq!(out(run(&req, "/work/state", 0o444)), b"17\n");
    req.argv[2] = "PRAGMA index_list('t'); PRAGMA index_info('ix');".into();
    let metadata = run(&req, "/work/state", 0o444);
    assert!(metadata.writes.is_empty());
    assert_eq!(out(metadata), b"0|ix|0|c|0\n0|0|k\n");
    req.argv[2] = "PRAGMA user_version=23;".into();
    let denied = run(&req, "/work/state", 0o644);
    assert_ne!(denied.status, 0);
    assert!(denied.writes.is_empty());
    assert!(src.read.get() - bytes < src.bytes.len() / 4);
    let bytes = src.read.get();
    assert_ne!(run(&req, "/work/other", 0o400).status, 0);
    assert_ne!(run(&req, "/work/state", 0o200).status, 0);
    req.dirs.insert("/work".into(), 0o600);
    assert_ne!(run(&req, "/work/state", 0o400).status, 0);
    assert_eq!(src.read.get(), bytes);
    req.dirs.clear();
    req.argv[2] = "DELETE FROM t;".into();
    let denied = run(&req, "/work/state", 0o644);
    assert_ne!(denied.status, 0);
    assert!(denied.writes.is_empty());
}

#[test]
fn diff_ranges_and_partial_lines() {
    let files = &[("/work/a", 0o400, b"b\nc\nd\n".as_slice())];
    let r = run(&["diff", "a", "-"], b"a\nb\nc\nD", files);
    assert_eq!(r.status, 1);
    assert_eq!(
        decode(&r.stdout_b64).unwrap(),
        b"0a1\n> a\n3c4\n< d\n---\n> D\n\\ No newline at end of file\n"
    );
    let r = run(
        &["diff", "-U0", "-L", "old", "-L", "new", "a", "-"],
        b"b\nd\n",
        files,
    );
    assert_eq!(r.status, 1);
    assert_eq!(
        decode(&r.stdout_b64).unwrap(),
        b"--- old\n+++ new\n@@ -2 +1,0 @@\n-c\n"
    );
    assert_eq!(run(&["diff", "a", "a"], b"", files).status, 0);
    assert_eq!(run(&["diff", "a", "x"], b"", files).status, 2);
}

#[test]
fn awk_patterns_state_and_error_paths() {
    let rows = b"blue,11\nred,20\nred,2\nblue,17";
    let group = r#"BEGIN {OFS=":"} $2 >= cutoff {sum[$1]+=$2} END {for (k in sum) print k,sum[k]}"#;
    let groups = pipe(&["awk", "-F,", "-v", "cutoff=10", group], rows);
    assert_eq!(pipe(&["sort"], &groups), b"blue:28\nred:20\n");
    let script =
        br#"/^red/,/blue/{if ($2<5) next; sub(/e/,"E",$1); printf "%02d %s %.1f\n",NR,$1,$NF/2}"#;
    assert_eq!(
        out(run(
            &["awk", "-F,", "-f", "p"],
            rows,
            &[("/work/p", 0o400, script)]
        )),
        b"02 rEd 10.0\n04 bluE 8.5\n"
    );
    assert_eq!(
        pipe(
            &["awk", r#"{print FNR,$2 ~ /^[0-9]+$/,substr($1,1,2)}"#],
            b"aba 31\nc xy\n"
        ),
        b"1 1 ab\n2 0 c\n"
    );
    assert_eq!(run(&["awk", "NR==2{exit 7}"], rows, &[]).status, 7);
    for prog in [
        "{print $(-1)}",
        "{print 1/0}",
        "{print 1 > file}",
        "BEGIN{system(\"x\")}",
        "/[/",
        "{RS=\";\"}",
        "{x++",
    ] {
        let r = run(&["awk", prog], rows, &[]);
        assert_eq!(r.status, 2, "{prog}");
        assert!(r.writes.is_empty());
    }
}

#[test]
fn rdf_projection_join_and_terms() {
    let ttl = r#"
        @prefix v: <urn:sample:> .
        # Duplicate statements describe one triple.
        v:a a v:City ; v:name "Brighton"@en, "Brighton"@fr ; v:zone v:w .
        v:b a v:City ; v:name 'East' ; v:zone v:e .
        v:c a v:City ; v:name "Saint, West" ; v:zone v:w .
        v:w v:code "X\u0031" ; v:pop 15 .
        v:e v:code "Q0" ; v:pop 7 .
        v:e v:pop 7 .
    "#;
    let q = r#"PREFIX v: <urn:sample:>
        SELECT DISTINCT ?name ?code WHERE {
        ?place a v:City ; v:name ?name ; v:zone ?z .
        ?z v:code ?code .
        FILTER(CONTAINS(STR(?code),"X"))
        FILTER(LANG(?name) != "fr")
        } ORDER BY ?name"#;
    let g = rdf::Graph::parse(ttl).unwrap();
    assert_eq!(g.triples().count(), 14);
    assert_eq!(g.select(q).unwrap().rows.len(), 2);
    let result=g.select("PREFIX v:<urn:sample:> SELECT ?s WHERE { ?s v:pop ?pop . FILTER(?pop > 5) } ORDER BY DESC(?pop) OFFSET 1 LIMIT 1").unwrap();
    assert_eq!(result.rows[0][0].as_ref().unwrap().value(), "urn:sample:e");
    let r = run(
        &[
            "sparql",
            "--data",
            "g",
            "--query",
            "query",
            "--results",
            "csv",
        ],
        b"",
        &[
            ("/work/g", 0o440, ttl.as_bytes()),
            ("/work/query", 0o640, q.as_bytes()),
        ],
    );
    assert_eq!(
        out(r),
        b"name,code\r\nBrighton,X1\r\n\"Saint, West\",X1\r\n"
    );
    assert_eq!(
        pipe(&["sparql", &q.replace("\"X\"", "\"Q\"")], ttl.as_bytes()),
        b"?name\t?code\n\"East\"\t\"Q0\"\n"
    );
    assert!(g.select("SELECT ?a WHERE {?a v:code ?k}").is_err());
    assert!(
        g.select("SELECT ?a WHERE {SERVICE <urn:other> {?a ?b ?c}}")
            .is_err()
    );
    assert!(rdf::Graph::parse("<urn:a> <urn:p> \"missing").is_err());
    assert!(rdf::Graph::parse("<urn:a> <urn:p> ?v .").is_err());
}
#[test]
fn rdf_distinct_and_repeated_variables() {
    let g =
        rdf::Graph::parse("<urn:a> <urn:p> <urn:a>, <urn:b> . <urn:b> <urn:p> <urn:b> .").unwrap();
    for (q, n) in [
        ("SELECT * WHERE {?x ?p ?x}", 2),
        ("SELECT ?p WHERE {?x ?p ?z}", 3),
        ("SELECT DISTINCT ?p WHERE {?x ?p ?z}", 1),
    ] {
        assert_eq!(g.select(q).unwrap().rows.len(), n);
    }
}

#[test]
fn deflate_multiple_output_blocks_and_limits() {
    let mut seed = 83u32;
    let mut input = vec![0; 95000];
    for x in &mut input {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        *x = (seed >> 24) as u8
    }
    for level in [0, 1, 6, 9] {
        let data = codec::gzip(&input, level).unwrap();
        assert!(data.len() > 65536);
        assert_eq!(codec::gunzip(&data).unwrap(), input);
    }
    assert!(codec::gzip(&vec![b'a'; LIMIT + 1], 3).is_err());
    let mut data = codec::gzip(&vec![b'a'; LIMIT], 6).unwrap();
    data.extend(codec::gzip(&[1], 1).unwrap());
    assert!(codec::gunzip(&data).is_err());
}

#[test]
fn rdf_preserves_first_seen_order_after_index_lookup() {
    let g = rdf::Graph::parse(
        r#"@prefix e: <urn:e:> .
      e:z e:p e:m ; e:name "Zulu" .
      e:a e:p e:m ; e:name "Alpha" .
      e:z e:p e:m .
      e:m e:type e:t ."#,
    )
    .unwrap();
    let q = "PREFIX e: <urn:e:> SELECT ?v WHERE { ?u e:p ?x ; e:name ?v . ?x e:type e:t }";
    let result = |s: &str| {
        g.select(s)
            .unwrap()
            .rows
            .into_iter()
            .map(|row| row[0].as_ref().unwrap().value().to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(result(q), ["Zulu", "Alpha"]);
    assert_eq!(result(&format!("{q} ORDER BY ?v")), ["Alpha", "Zulu"]);
}

#[test]
fn chunks_preserve_records_and_stop_at_the_first_satisfied_request() {
    let mut wc = Counts::default();
    let data = b"skip\nab\tfoo\nab\tbar";
    for width in 1..=data.len() {
        let mut bytes = vec![];
        let status = grep_stream(&["grep", "-n", "^ab"], data.chunks(width), |s| {
            extend(&mut bytes, s)
        })
        .unwrap();
        assert_eq!(
            (status, bytes.as_slice()),
            (0, b"2:ab\tfoo\n3:ab\tbar\n".as_slice())
        );
    }
    let mut pulls = 0;
    let parts = [b"sk".as_slice(), b"ip\nab\tf", b"oo\n", b"ab\tbar"]
        .into_iter()
        .inspect(|_| pulls += 1);
    assert_eq!(
        grep_stream(&["grep", "-m1", "ab"], parts, |b| wc.update(b)).unwrap(),
        0
    );
    assert_eq!(pulls, 3);
    assert_eq!(wc.totals(), [1, 2, 7, 11]);
    let mut parts = data.split_inclusive(|&b| b == 10);
    assert_eq!(
        grep_stream(&["grep", "-q", "skip"], &mut parts, |_| panic!()).unwrap(),
        0
    );
    assert_eq!(parts.next(), Some(b"ab\tfoo\n".as_slice()));
    assert!(grep_stream(&["grep", "."], [b"x"], |_| Err("broken pipe".into())).is_err());
    assert!(grep_stream(&["grep", "."], [vec![1; LIMIT], vec![1]], |_| Ok(())).is_err());
    let mut counts = Counts::default();
    for b in data.chunks(1) {
        counts.update(b).unwrap()
    }
    assert_eq!(counts.totals(), [2, 5, data.len() as u64, 11]);
}
#[test]
fn numeric_keys_and_posix_alternatives() {
    assert_eq!(
        pipe(
            &["sort", "-nu"],
            b"0\n-0\n-.1\n-9007199254740992\n-9007199254740993\n01.0110\n1.011\n1.01101\n"
        ),
        b"-9007199254740993\n-9007199254740992\n-.1\n0\n01.0110\n1.01101\n"
    );
    assert_eq!(
        pipe(&["grep", "-Eo", "a|ab|[|]"], b"ab|aba"),
        b"ab\n|\nab\na\n"
    );
    assert_eq!(pipe(&["rg", "-o", "a|ab"], b"ab"), b"a\n");
    assert_eq!(pipe(&["wc", "-L"], b"a\tb\n123\r4"), b"9\n");
    assert_eq!(pipe(&["wc", "-m"], "xé\n".as_bytes()), b"4\n");
}

fn request(argv: &[&str], stdin: Vec<u8>) -> NativeRequest {
    NativeRequest {
        v: 1,
        cwd: "/work".into(),
        argv: argv.iter().map(|s| s.to_string()).collect(),
        stdin,
        ..Default::default()
    }
}

fn interrupt(r: NativeRequest, at: usize) {
    let polls = core::cell::Cell::new(0);
    // A one-shot signal must survive cleanup and error translation.
    let stop = || {
        polls.set(polls.get() + 1);
        polls.get() == at
    };
    let reply = invoke_native(
        r,
        protocol::Context {
            cancelled: &stop,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(polls.get(), at);
    assert_eq!(reply, failure(130, "cancelled"));
}

#[test]
fn interrupt_in_flight_and_discard_effects() {
    for (args, input) in [
        (vec!["grep", "-c", "missing"], b"line\n".repeat(10000)),
        (vec!["sed", "s/a/b/g"], b"a".repeat(24000)),
        (vec!["awk", "{n++} END{print n}"], b"1\n".repeat(10000)),
        (vec!["sort", "-u"], b"b\na\n".repeat(10000)),
        (vec!["gzip", "-c"], vec![0; 256000]),
        (
            vec!["gunzip", "-c"],
            codec::gzip(&vec![0; 256000], 6).unwrap(),
        ),
        (vec!["wc"], vec![32; 256000]),
        (
            vec![
                "sqlite3",
                "db",
                "CREATE TABLE t(i); BEGIN; WITH RECURSIVE s(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM s WHERE i<5000) INSERT INTO t SELECT * FROM s; COMMIT;",
            ],
            vec![],
        ),
        (
            vec![
                "sqlite3",
                ":memory:",
                "WITH RECURSIVE t(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM t WHERE i<10000) SELECT sum(i) FROM t;",
            ],
            vec![],
        ),
    ] {
        interrupt(request(&args, input), 8)
    }
    // A finished first file already staged a write and a remove.
    let mut r = request(&["gzip", "a", "b"], vec![]);
    for (p, len) in [("/work/a", 32), ("/work/b", 260000)] {
        r.files.insert(
            p.into(),
            NativeFile {
                mode: 0o600,
                data: vec![1; len],
            },
        );
    }
    interrupt(r, 10);
    let mut r = request(&["sed", "-i.orig", "s/a/b/", "a", "b"], vec![]);
    for (p, len) in [("/work/a", 1), ("/work/b", 5000)] {
        r.files.insert(
            p.into(),
            NativeFile {
                mode: 0o600,
                data: b"a\n".repeat(len),
            },
        );
    }
    interrupt(r, 10);
}

#[test]
fn cancelled_merge_and_cached_vm_are_reusable() {
    use core::cell::Cell;
    let steps = Cell::new(0);
    let mut db = sql::Connection::open_memory().unwrap();
    db.execute("CREATE TABLE t(i)").unwrap();
    let insert = "WITH RECURSIVE s(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM s WHERE i<4096) INSERT INTO t SELECT * FROM s;";
    let stop = || {
        steps.set(steps.get() + 1);
        steps.get() == 12
    };
    let params = sql::Params::default();
    assert!(
        db.execute_params_interruptible(insert, &params, &stop)
            .is_err()
    );
    assert!(db.query("select i from t").unwrap().rows.is_empty());
    db.execute(insert).unwrap();
    let q = "select sum(i) from t";
    let sum = db.query(q).unwrap();
    steps.set(0);
    assert!(db.query_params_interruptible(q, &params, &stop).is_err());
    assert_eq!(db.query(q).unwrap().rows, sum.rows);
    // The actual comparison loop must stop, even if no opcode is dispatched.
    steps.set(0);
    let mut budget = Budget::new(&stop);
    let comparisons = Cell::new(0);
    let r = graphitesql::util::sorter::try_sqlite_sort_by(
        (0..4096).collect(),
        |a, b| {
            comparisons.set(comparisons.get() + 1);
            a.cmp(b)
        },
        || budget.tick(),
    );
    assert_eq!(r.unwrap_err(), "cancelled");
    assert_eq!(comparisons.get(), 11 * 256);
}

#[test]
fn snapshot_count_stops_inside_single_opcode() {
    use alloc::rc::Rc;
    use core::cell::Cell;
    struct Image(Vec<u8>, Cell<usize>);
    impl sql::Pages for Image {
        fn size(&self) -> u64 {
            self.0.len() as u64
        }
        fn read_exact_at(&self, o: u64, b: &mut [u8]) -> Result<()> {
            self.1.set(self.1.get() + 1);
            b.copy_from_slice(&self.0[o as usize..][..b.len()]);
            Ok(())
        }
    }
    let mut db = sql::Connection::open_memory().unwrap();
    db.execute_batch("CREATE TABLE t(x); WITH RECURSIVE s(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM s WHERE i<350) INSERT INTO t SELECT zeroblob(3200) FROM s;").unwrap();
    let src = Rc::new(Image(db.serialize().unwrap(), Cell::new(0)));
    assert!(src.0.len() > LIMIT);
    let run = |cancelled: &dyn Fn() -> bool| {
        invoke_native(
            request(&["/bin/sqlite3", "db", "select count(*) from t;"], vec![]),
            protocol::Context {
                cancelled,
                snapshot: Some(protocol::Snapshot {
                    path: "/work/db".into(),
                    mode: 0o400,
                    pages: src.clone(),
                }),
                ..Default::default()
            },
        )
        .unwrap()
    };
    let normal = run(&|| false);
    assert_eq!(normal.stdout, b"350\n");
    let all = src.1.replace(0);
    assert!(all > 64);
    assert_eq!(run(&|| src.1.get() >= 1), failure(130, "cancelled"));
    assert_eq!(src.1.replace(0), 1);
    assert_eq!(run(&|| src.1.get() >= 16), failure(130, "cancelled"));
    assert_eq!(src.1.get(), 16);
}

#[test]
fn cancelled_stream_does_not_fetch_the_next_chunk() {
    use core::cell::Cell;
    let reads = Cell::new(0);
    let chunks = (0..128).map(|_| {
        reads.set(reads.get() + 1);
        b"nonmatch\n"
    });
    assert_eq!(
        grep_stream_with_cancel(&["grep", "absent"], chunks, |_| panic!(), &|| reads.get()
            == 3)
        .unwrap_err(),
        "cancelled"
    );
    assert_eq!(reads.get(), 3);
}

#[test]
fn raw_and_v1_agree_for_aliases_binary_and_limits() {
    for args in [
        vec!["/bin/egrep", "X"],
        vec!["fgrep", "Y"],
        vec!["rg", "X"],
        vec!["gzip", "-c"],
        vec!["gunzip"],
        vec!["zcat"],
        vec!["sqlite3", ":memory:", "SELECT 4;"],
    ] {
        assert!(owns(args[0]));
        let input = b"X\x00\xff\n".to_vec();
        let raw = invoke_native(request(&args, input.clone()), Default::default()).unwrap();
        assert_eq!(wire(raw), run(&args, &input, &[]));
    }
    assert!(invoke_native(request(&["other"], vec![]), Default::default()).is_none());
    let invalid = invoke_native(request(&["wc"], vec![0; LIMIT + 1]), Default::default()).unwrap();
    assert!(invalid.status != 0 && invalid.stdout.is_empty());
    let r = invoke_with_cancel(br#"{"v":1,"argv":["gzip"],"cwd":"/"}"#, &|| true).unwrap();
    assert_eq!(
        serde_json::from_slice::<Reply>(&r).unwrap(),
        wire(failure(130, "cancelled"))
    );
}

#[test]
fn stable_merges_across_files_and_strict_v1() {
    let mut rows = Vec::new();
    for i in 0..1803 {
        rows.push(format!("{} {i}\n", i * 317 % 17));
    }
    let first = rows[..732].concat();
    let second = rows[732..].concat();
    let sorted = run(
        &["sort", "-s", "-k1,1n", "one", "two"],
        b"",
        &[
            ("/work/one", 0o400, first.as_bytes()),
            ("/work/two", 0o600, second.as_bytes()),
        ],
    );
    rows.sort_by_key(|r| r.split_once(' ').unwrap().0.parse::<u32>().unwrap());
    assert_eq!(out(sorted), rows.concat().as_bytes());
    for b in [
        br#"{"v":1,"argv":["wc"],"cwd":"/","extra":0}"#.as_slice(),
        br#"{"v":1,"argv":["wc"],"cwd":"/","files":{"/x":{"mode":384,"data_b64":"","extra":0}}}"#,
        br#"{"v":1,"v":1,"argv":["wc"],"cwd":"/"}"#,
    ] {
        assert_eq!(
            serde_json::from_slice::<Reply>(&invoke(b).unwrap()).unwrap(),
            wire(failure(2, "invalid request"))
        );
    }
}

#[test]
fn returning_a_row_does_not_reset_the_instruction_budget() {
    let db = sql::Connection::open_memory().unwrap();
    let polls = core::cell::Cell::new(0usize);
    let rows=db.query_params_interruptible("WITH RECURSIVE s(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM s WHERE i<1024) SELECT i FROM s ORDER BY i DESC",&sql::Params::default(),&||{polls.set(polls.get()+1);false}).unwrap().rows;
    assert_eq!(rows.len(), 1024);
    for (i, row) in rows.iter().enumerate() {
        assert_eq!(row[0], sql::Value::Integer(1024 - i as i64));
    }
    assert!(polls.get() > 1 && polls.get() < rows.len());
}

#[test]
fn gzip_sink_retains_only_history_and_checks_each_member() {
    // The distance crosses both a chunk and the sliding history boundary.
    let mut seed = 31u32;
    let pattern: Vec<u8> = (0..30001)
        .map(|_| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (seed >> 24) as u8
        })
        .collect();
    let original = pattern.repeat(90);
    let mut data = vec![31, 139, 8, 0, 0, 0, 0, 0, 0, 3];
    data.extend(miniz_oxide::deflate::compress_to_vec(&original, 6));
    data.extend(crc32fast::hash(&original).to_le_bytes());
    data.extend((original.len() as u32).to_le_bytes());
    data.extend(codec::gzip(&pattern, 6).unwrap());
    data.extend([0, 0]);
    let expected = pattern.repeat(91);
    let mut offset = 0;
    let size = codec::gunzip_into(&data, expected.len(), &|| false, |chunk| {
        assert!((1..=16384).contains(&chunk.len()));
        assert_eq!(chunk, &expected[offset..offset + chunk.len()]);
        offset += chunk.len();
        Ok(())
    });
    assert_eq!(size, Ok(expected.len()));
    assert_eq!(offset, expected.len());
    assert_eq!(codec::gunzip(&data).unwrap_err(), "decompression limit");
    let mut sent = 0;
    assert_eq!(
        codec::gunzip_into(&data, expected.len() - 1, &|| false, |chunk| {
            sent += chunk.len();
            Ok(())
        })
        .unwrap_err(),
        "decompression limit"
    );
    assert!(sent < expected.len());
    let trailer = data.len() - 10;
    data[trailer] ^= 1;
    assert!(codec::gunzip_into(&data, expected.len(), &|| false, |_| Ok(())).is_err());
    assert!(codec::gunzip_into(&data[..trailer], expected.len(), &|| false, |_| Ok(())).is_err());
}

#[test]
fn gzip_sink_failure_or_interrupt_stops_delivery() {
    use core::cell::Cell;
    let data = codec::gzip(&vec![7; 120000], 6).unwrap();
    let chunks = Cell::new(0);
    let result = codec::gunzip_into(&data, LIMIT, &|| chunks.get() == 2, |_| {
        chunks.set(chunks.get() + 1);
        Ok(())
    });
    assert_eq!(result.unwrap_err(), "cancelled");
    assert_eq!(chunks.get(), 2);
    let mut calls = 0;
    let error = codec::gunzip_into(&data, LIMIT, &|| false, |_| {
        calls += 1;
        Err("write failed".into())
    });
    assert_eq!(error.unwrap_err(), "write failed");
    assert_eq!(calls, 1);
}

#[test]
fn correlated_lookups_reuse_autoindex_and_respect_opt_out() {
    let init = "CREATE TABLE parent(id INTEGER);
        INSERT INTO parent VALUES(3),(1),(NULL),(2),(1),(7);
        CREATE TABLE child(owner INTEGER, tag TEXT);
        INSERT INTO child VALUES(1,'x'),(2,'y'),(1,'a'),(NULL,'z'),(1,'x'),(3,'a');";
    let query = "SELECT p.id,
        (SELECT c.tag FROM child c WHERE c.owner=p.id
         GROUP BY c.tag ORDER BY count(*) DESC,c.tag LIMIT 1),
        (SELECT count(*) FROM child c WHERE c.owner=p.id AND c.tag=(
            SELECT d.tag FROM child d WHERE d.owner=p.id
            GROUP BY d.tag ORDER BY count(*) DESC,d.tag LIMIT 1))
        FROM parent p ORDER BY p.rowid";
    for setting in ["ON", "OFF"] {
        let setup = format!("{init} PRAGMA automatic_index={setting};");
        let plan = format!("EXPLAIN QUERY PLAN {query}");
        let explain =
            String::from_utf8(pipe(&["sqlite3", ":memory:", &setup, &plan], b"")).unwrap();
        assert_eq!(
            explain.matches("USING AUTOMATIC").count(),
            if setting == "ON" { 3 } else { 0 },
            "{explain}"
        );
        assert_eq!(
            pipe(&["sqlite3", ":memory:", &setup, query], b""),
            b"3|a|1\n1|x|2\n||0\n2|y|1\n1|x|2\n7||0\n"
        );
    }
}

#[test]
fn metadata_scan_keeps_progress_across_rows() {
    use core::cell::Cell;
    let mut db = sql::Connection::open_memory().unwrap();
    let cols = (0..128).map(|i| format!("c{i}")).collect::<Vec<_>>();
    db.execute(&format!("CREATE TABLE t({})", cols.join(",")))
        .unwrap();
    let polls = Cell::new(0);
    let query = "PRAGMA table_info(t)";
    let r = db.query_params_interruptible(query, &sql::Params::default(), &|| {
        polls.set(polls.get() + 1);
        polls.get() == 2
    });
    assert!(r.unwrap_err().to_string().contains("cancelled"));
    assert_eq!(polls.get(), 2);
    assert_eq!(db.query(query).unwrap().rows.len(), cols.len());
}

#[test]
fn sed_distinguishes_script_errors_from_unreadable_inputs() {
    let files = [("/work/file", 0o644, b"before\n".as_slice())];
    for (args, code) in [
        (vec!["sed", "-i", "s/unfinished", "file"], 1),
        (vec!["sed", "-i", "s/unfinished"], 1),
        (vec!["sed", "-i", "p"], 4),
        (vec!["sed", "-f", "absent", "file"], 4),
        (vec!["sed", "-n", "p", "absent"], 2),
    ] {
        let r = run(&args, b"", &files);
        assert_eq!(r.status, code, "{args:?}");
        assert!(r.writes.is_empty() && r.removes.is_empty());
        assert!(!r.stderr_b64.is_empty());
    }
    let r = run(&["sed", "-n", "p", "absent", "file"], b"", &files);
    assert_eq!(r.status, 2);
    assert_eq!(decode(&r.stdout_b64).unwrap(), b"before\n");
}

#[test]
fn shell_routes_same_statement_through_policy_and_execution() {
    let long = format!(
        "insert into t values('{}') returning length(k);",
        "x".repeat(8192)
    );
    let r = run(
        &[
            "sqlite3",
            "-cmd",
            "create table t(k);",
            ":memory:",
            &long,
            ".read script",
            "select count(*) from t;",
        ],
        b"ignored invalid SQL",
        &[
            (
                "/work/script",
                0o400,
                b".read nested\n\n select 'a;b'; -- tail\n",
            ),
            ("/work/nested", 0o400, b"begin; delete from t; rollback;"),
        ],
    );
    assert_eq!(out(r), b"8192\na;b\n1\n");
    for statement in [
        "attach 'test' as x",
        "insert into t values(1)",
        "pragma user_version=1",
    ] {
        let r = run(&["sqlite3", "-readonly", ":memory:", statement], b"", &[]);
        assert_eq!(r.status, 1);
        assert!(r.writes.is_empty());
    }
    let r = run(&["sqlite3", ":memory:"], b" ; -- blank\n", &[]);
    assert_eq!(out(r), b"");
}

#[test]
fn sort_combines_global_and_per_key_flags() {
    let data = b"a:3\nB:23\nc:3\na:13\nb:5";
    assert_eq!(
        pipe(&["sort", "-f", "-t:", "-k2,2nr", "-k1,1"], data),
        b"B:23\na:13\nb:5\na:3\nc:3\n"
    );
    assert_eq!(
        pipe(&["sort", "-u", "-t:", "-k2,2n"], data),
        b"a:3\nb:5\na:13\nB:23\n"
    );
}

#[test]
fn discovery_and_execution_share_operands_including_scripts_and_aliases() {
    for (argv, files, reads_stdin) in [
        (
            vec!["/bin/egrep", "-nm2", "-ek", "--", "-in"],
            vec!["-in"],
            false,
        ),
        (vec!["fgrep", "-f-", "a"], vec!["a", "-"], true),
        (vec!["rg", "--ignore-case", "hidden", "a"], vec!["a"], false),
        (
            vec!["sed", "-ni.bak", "-fedit", "in"],
            vec!["in", "edit"],
            false,
        ),
        (vec!["sort", "-nrk2,2", "-oout"], vec!["out"], true),
        (vec!["uniq", "src", "-"], vec!["src", "-"], false),
        (vec!["tr", "a", "b"], vec![], true),
        (
            vec!["jq", "--arg", "k", "secret", "--from-file", "prog", "src"],
            vec!["src", "prog"],
            false,
        ),
        (vec!["jq", "-n", "."], vec![], false),
        (
            vec!["awk", "-F:", "-f", "prog", "k=hidden", "src"],
            vec!["prog", "src"],
            false,
        ),
        (
            vec!["sparql", "-d", "in", "--query", "q"],
            vec!["in", "q"],
            false,
        ),
        (vec!["csvcut", "--columns", "x,y", "in"], vec!["in"], false),
        (
            vec!["diff", "-L", "a", "-U2", "x", "y"],
            vec!["x", "y"],
            false,
        ),
        (vec!["base64", "--wrap", "0", "src"], vec!["src"], false),
        (vec!["zcat", "src"], vec!["src"], false),
    ] {
        let mut req = request(&argv, vec![]);
        assert!(owns(argv[0]));
        let direct = invoke_native(req.clone(), Default::default()).unwrap();
        let args = core::mem::take(&mut req.argv);
        let plan = prepare(&args).unwrap();
        let got = plan.inputs(&[]).unwrap();
        assert_eq!(got.files, files, "{argv:?}");
        assert_eq!(got.reads_stdin, reads_stdin, "{argv:?}");
        assert_eq!(plan.invoke(req, Default::default()), direct, "{argv:?}");
    }
    let bad = request(&["grep", "-m"], vec![]);
    let plan = prepare(&bad.argv).unwrap();
    assert_eq!(plan.inputs(&[]).unwrap(), Inputs::default());
    assert_eq!(plan.invoke(bad.clone(), Default::default()).status, 2);
    let other = request(&["sed", "-i", "s/a/b/", "a"], vec![]);
    let denied = prepare(&bad.argv)
        .unwrap()
        .invoke(other, Default::default());
    assert!(denied.writes.is_empty());
    assert_eq!(denied.stderr, b"grep: argument mismatch\n");
}

#[test]
fn sql_inputs_ignore_dot_commands_in_literals_and_unused_stdin() {
    let args = request(
        &[
            "sqlite3",
            "-readonly",
            "-separator",
            "hidden",
            "-cmd",
            ".read 'setup'",
            "state",
            "select '\n.read forbidden\n';\n.read after",
        ],
        vec![],
    );
    let inputs = prepare(&args.argv).unwrap();
    let q = inputs.inputs(b".read stale\n").unwrap();
    assert_eq!(q.files, ["setup", "after"]);
    assert_eq!(q.database, Some(("state", true)));
    assert!(!q.reads_stdin);
    let args = request(&["sqlite3", ":memory:"], vec![]);
    let plan = prepare(&args.argv).unwrap();
    let q = plan.inputs(b".read work\n").unwrap();
    assert_eq!(q.files, ["work"]);
    assert!(q.reads_stdin && q.database.is_none());
}

#[test]
fn filter_carries_a_partial_quartet_across_read_boundaries() {
    let mut src = vec![b'\n'; 16383];
    src.extend_from_slice(b"Y\nWJj\nZHg=\n");
    let r = run(&["base64", "-d", "in"], b"", &[("/work/in", 0o400, &src)]);
    assert_eq!(out(r), b"abcdx");
    interrupt(request(&["base64", "-di"], vec![b' '; 210000]), 8);
}

#[test]
fn shell_directives_advance_by_original_utf8_line_lengths() {
    let src = "  .separator  |   \r\n.header on\nselect 'á;字' as s, 9 as k;\n";
    assert_eq!(
        pipe(&["sqlite3", ":memory:"], src.as_bytes()),
        "s|k\ná;字|9\n".as_bytes()
    );
    assert_eq!(pipe(&["base64", "-di"], b"Y!Q=="), b"a");
    assert_eq!(pipe(&["base64", "-iw0"], b"a"), b"YQ==");
}

#[test]
fn workspace_modes_distinguish_directories_from_files() {
    for mode in [0o1644, 0o2644, 0o4644] {
        let reply = run(&["wc", "-c", "in"], &[], &[("/work/in", mode, b"abc")]);
        assert_ne!(reply.status, 0, "file {mode:o}");
        assert!(reply.stdout_b64.is_empty() && reply.writes.is_empty());
    }
    for mode in [0o2775, 0o1775, 0o3775, 0o4775, 0o2675] {
        let mut r = request(&["sort", "-o", "out"], b"b\na\n".to_vec());
        r.dirs.insert("/work".into(), mode);
        let reply = invoke_native(r, Default::default()).unwrap();
        if mode == 0o2775 {
            assert_eq!(reply.status, 0);
            let file = &reply.writes["/work/out"];
            assert_eq!(file.mode, 0o644);
            assert_eq!(file.data, b"a\nb\n");
        } else {
            assert_ne!(reply.status, 0, "directory {mode:o}");
            assert!(reply.writes.is_empty());
        }
    }
}

#[test]
fn workspace_modes_reject_invalid_snapshots_before_page_access() {
    struct Unopened;
    impl sql::Pages for Unopened {
        fn size(&self) -> u64 {
            panic!("snapshot opened")
        }
        fn read_exact_at(&self, _: u64, _: &mut [u8]) -> Result<()> {
            panic!("snapshot read")
        }
    }
    for mode in [0o1644, 0o2644, 0o4644, 0o200] {
        let reply = invoke_native(
            request(&["sqlite3", "db", ".tables"], vec![]),
            protocol::Context {
                snapshot: Some(protocol::Snapshot {
                    path: "/work/db".into(),
                    mode,
                    pages: alloc::rc::Rc::new(Unopened),
                }),
                ..Default::default()
            },
        )
        .unwrap();
        assert_ne!(reply.status, 0);
        assert!(reply.stdout.is_empty() && reply.writes.is_empty());
    }
}
