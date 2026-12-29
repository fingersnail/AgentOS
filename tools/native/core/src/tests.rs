use super::*;
use serde_json::{Value, json};

#[test]
fn direct_inflate_publishes_only_verified_members_to_an_opened_file() {
    use core::cell::Cell;
    struct Local {
        fs: Memory<'static>,
        limit: usize,
        polls: Cell<usize>,
    }
    impl Workspace for Local {
        fn stat(&self, path: &str) -> Result<Option<Stat>> {
            self.fs.stat(path)
        }
        fn read(&self, path: &str) -> Result<Vec<u8>> {
            self.fs.read(path)
        }
        fn write(&mut self, _: &str, _: &[u8], _: u16) -> Result<()> {
            panic!("copied output")
        }
        fn write_owned(&mut self, p: &str, bytes: Vec<u8>, mode: u16) -> Result<()> {
            assert!(bytes.len() <= self.limit);
            self.fs.write_owned(p, bytes, mode)
        }
        fn list(&self, _: &str) -> Result<Vec<String>> {
            panic!("view scan")
        }
        fn mkdir(&mut self, _: &str, _: u16) -> Result<()> {
            panic!()
        }
        fn chmod(&mut self, p: &str, mode: u16) -> Result<()> {
            self.fs.chmod(p, mode)
        }
        fn remove(&mut self, _: &str) -> Result<()> {
            panic!()
        }
        fn redirect_limit(&self, _: &str) -> Result<usize> {
            Ok(self.limit)
        }
        fn cancelled(&self) -> bool {
            let n = self.polls.get();
            self.polls.set(n.saturating_sub(1));
            n == 0
        }
    }
    let plain: Vec<u8> = (0..400_000).map(|i| (i % 251) as u8).collect();
    let mut compressed = wagent_native_data::codec::gzip(&plain, 6)
        .unwrap()
        .repeat(3);
    let mut view = Local {
        fs: Memory::default(),
        limit: 3 * plain.len(),
        polls: Cell::new(usize::MAX),
    };
    view.fs.dirs.insert("/".into(), 0o755);
    view.fs.write("/in.gz", &compressed, 0o400).unwrap();
    let mut session = Session::new("/").unwrap();
    let mut run = |fs: &mut dyn Workspace, src: &str, input: &[u8]| {
        session.run(fs, &["bash".into(), "-c".into(), src.into()], input)
    };
    let out = run(
        &mut view,
        "umask 027; cat in.gz | command gzip -d >out",
        &[],
    );
    assert_eq!(out.status, 0, "{:?}", String::from_utf8_lossy(&out.stderr));
    assert!(out.stdout.is_empty());
    assert_eq!(view.fs.files["/out"].data, plain.repeat(3));
    #[cfg(target_os = "linux")]
    differential::check_inflate(&compressed, out.status, &view.fs.files["/out"].data);
    assert_eq!(view.fs.files["/out"].mode, 0o640);
    assert_ne!(run(&mut view, "zcat in.gz", &[]).status, 0);
    assert_ne!(run(&mut view.fs, "gzip -d >other", &compressed).status, 0);
    view.chmod("/out", 0o400).unwrap();
    assert_ne!(run(&mut view, "gzip -dc in.gz >out", &[]).status, 0);
    assert_eq!(view.fs.files["/out"].data.len(), view.limit);
    view.chmod("/out", 0o600).unwrap();
    view.limit -= 1;
    assert_ne!(run(&mut view, "gunzip -c in.gz >out", &[]).status, 0);
    assert!(view.fs.files["/out"].data.is_empty());
    view.limit += 1;
    assert_eq!(run(&mut view, "zcat in.gz >out", &[]).status, 0);
    assert_eq!(view.fs.files["/out"].mode, 0o600);
    let long = run(&mut view, "gzip --decompress --stdout in.gz >out", &[]);
    assert_eq!(long.status, 0);
    assert_eq!(view.fs.files["/out"].data.len(), view.limit);
    assert_ne!(run(&mut view, "gzip -dct in.gz >out", &[]).status, 0);
    assert!(view.fs.files["/out"].data.is_empty());
    view.polls.set(20);
    assert_ne!(run(&mut view, "gzip -d >out", &compressed).status, 0);
    assert!(view.fs.files["/out"].data.is_empty());
    view.polls.set(usize::MAX);
    let crc = compressed.len() - 8;
    compressed[crc] ^= 1;
    assert_ne!(run(&mut view, "gunzip >out", &compressed).status, 0);
    assert!(view.fs.files["/out"].data.is_empty());
    view.fs
        .write("/gzip", b"#!/bin/sh\necho local\n", 0o700)
        .unwrap();
    assert_eq!(
        run(&mut view, "PATH=/:/bin gzip -d >out", &compressed).status,
        0
    );
    assert_eq!(view.fs.files["/out"].data, b"local\n");
}

#[test]
fn independent_sql_workers_have_private_connections_and_stack_budgets() {
    extern crate std;
    let start = std::sync::Barrier::new(8);
    std::thread::scope(|workers| {
        for i in 0..8 {
            let start = &start;
            workers.spawn(move || {
                let cmd = format!(
                    "sqlite3 :memory: 'CREATE TABLE t(id); INSERT INTO t VALUES ({i}); SELECT id FROM (SELECT * FROM t);'"
                );
                start.wait();
                let output = sh(&cmd);
                assert_eq!(output["status"], 0, "{output}");
                assert_eq!(output["stdout_b64"], B64.encode(format!("{i}\n")));
            });
        }
    });
}
#[test]
fn empty_read_and_empty_loop_cannot_restart_a_descriptor_or_replenish_fuel() {
    let r = sh("while :; do :; done; echo wrong");
    assert_ne!(r["status"], 0);
    assert_eq!(r["stdout_b64"], "");
    let r = sh("echo a | sh -c 'read x; read y || echo \"$x/$y\"; cat'");
    assert_eq!(r["status"], 0, "{r:?}");
    assert_eq!(r["stdout_b64"], B64.encode("a/\n"));
}
#[test]
fn owned_stdin_survives_plain_cat_and_a_redirect_takes_precedence_over_a_pipe() {
    let input = vec![0xff; MAX_BYTES];
    let ptr = input.as_ptr();
    let out = dispatch_native(
        NativeRequest {
            v: 1,
            cwd: "/d".into(),
            argv: vec!["cat".into(), "-".into(), "-".into()],
            stdin: input,
            ..Default::default()
        },
        Default::default(),
    );
    assert_eq!(out.status, 0);
    assert_eq!(out.stdout.len(), MAX_BYTES);
    assert_eq!(out.stdout.as_ptr(), ptr);
    assert!(out.stdout.iter().all(|&b| b == 0xff));
    let out = sh("printf 'x' > f; printf 'discard' | cat <f | cat - - | base64");
    assert_eq!(out["status"], 0);
    assert_eq!(out["stdout_b64"], B64.encode(b"eA==\n"));
}

#[test]
fn handing_off_an_owned_buffer_retains_the_allocation_and_the_limits() {
    let mut fs = Memory::default();
    let bytes = vec![42; MAX_BYTES];
    let address = bytes.as_ptr();
    fs.write_owned("/item", bytes, 0o600).unwrap();
    assert_eq!(fs.files["/item"].data.as_ptr(), address);
    assert!(fs.append_owned("/item", vec![0], 0o600).is_err());
    assert!(
        fs.write_owned("/other", vec![0; 2 * MAX_BYTES + 1], 0o600)
            .is_err()
    );
    assert_eq!(fs.files["/item"].data.len(), MAX_BYTES);
    assert_eq!(fs.files["/item"].mode, 0o600);
    fs.write_owned("/other", vec![1; MAX_BYTES], 0o700).unwrap();
    assert_eq!(fs.used, 2 * MAX_BYTES);
    fs.rename("/other", "/item").unwrap();
    assert_eq!(fs.used, MAX_BYTES);
    fs.write("/item", b"u", 0o644).unwrap();
    fs.append("/item", b"v", 0o644).unwrap();
    assert_eq!(fs.used, 2);
    fs.remove("/item").unwrap();
    assert_eq!(fs.used, 0);
}

#[test]
fn independent_workspace_counts_total_without_changing_command_or_wire_limits() {
    let mut fs = Memory::default();
    let files = (0..16)
        .map(|i| {
            (
                format!("/part{i}"),
                NativeFile {
                    mode: 0o600,
                    data: vec![0; MAX_BYTES - usize::from(i == 15)],
                },
            )
        })
        .collect();
    fs.load(&mut NativeRequest {
        cwd: "/".into(),
        files,
        ..Default::default()
    })
    .unwrap();
    assert_eq!(fs.used, WORKSPACE_BYTES - 1);
    fs.append("/part15", b"x", 0o600).unwrap();
    assert_eq!(fs.used, WORKSPACE_BYTES);
    assert!(fs.write("/excess", b"x", 0o600).is_err());
    assert!(fs.stat("/excess").unwrap().is_none());
    fs.remove("/part14").unwrap();
    assert!(fs.append("/part15", b"y", 0o600).is_err());
    fs.write("/part14", &vec![0; MAX_BYTES], 0o600).unwrap();
    assert_eq!(fs.used, WORKSPACE_BYTES);
    let mut wire = br#"{"v":1,"argv":["true"],"cwd":"/"}"#.to_vec();
    wire.resize(2 * MAX_BYTES, b' ');
    let status =
        |v: &[u8]| serde_json::from_slice::<Value>(&dispatch(v)).unwrap()["status"].clone();
    assert_eq!(status(&wire), 0);
    wire.push(b' ');
    assert_eq!(status(&wire), 2);
}

#[test]
fn native_bytes_preserve_ownership_modes_and_cancellation() {
    let mut req = NativeRequest {
        v: 1,
        cwd: "/job".into(),
        argv: vec![
            "/bin/sh".into(),
            "-c".into(),
            "chmod 640 raw && cat raw".into(),
        ],
        ..Default::default()
    };
    let bytes = vec![0xff, 0, 42, 10];
    let address = bytes.as_ptr();
    req.files.insert(
        "/job/raw".into(),
        NativeFile {
            mode: 0o600,
            data: bytes,
        },
    );
    let encoded = to_wire(invoke_native(req.clone(), Default::default()).unwrap());
    let expected = dispatch(
        serde_json::to_vec(&json!({
            "v":1,"cwd":"/job","argv":req.argv,
            "files":{"/job/raw":{"mode":384,"data_b64":B64.encode([255,0,42,10])}}
        }))
        .unwrap()
        .as_slice(),
    );
    assert_eq!(encoded, expected);
    let stopped = invoke_native(
        req.clone(),
        protocol::Context {
            cancelled: &|| true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(stopped.status, 130);
    assert!(stopped.writes.is_empty());
    let mut other = req.clone();
    other.argv = vec!["sed".into()];
    assert!(invoke_native(other.clone(), Default::default()).is_none());
    other.v = 2;
    assert_eq!(invoke_native(other, Default::default()).unwrap().status, 2);
    let r = invoke_native(req, Default::default()).unwrap();
    assert_eq!(r.status, 0);
    assert_eq!(r.stdout, [255, 0, 42, 10]);
    assert_eq!(r.writes["/job/raw"].mode, 0o640);
    assert_eq!(r.writes["/job/raw"].data.as_ptr(), address);
}

#[test]
fn pinned_revisions_for_sql_and_streaming_filters() {
    use alloc::rc::Rc;
    use core::cell::Cell;
    struct Source {
        bytes: Vec<u8>,
        count: Cell<usize>,
    }
    impl Pages for Source {
        fn size(&self) -> u64 {
            self.bytes.len() as u64
        }
        fn read_exact_at(&self, offset: u64, dst: &mut [u8]) -> Result<()> {
            let at = usize::try_from(offset).unwrap();
            dst.copy_from_slice(&self.bytes[at..at + dst.len()]);
            self.count.set(self.count.get() + dst.len());
            Ok(())
        }
    }
    struct View(Rc<Source>);
    impl Workspace for View {
        fn stat(&self, path: &str) -> Result<Option<Stat>> {
            Ok(match path {
                "/" | "/work" => Some(Stat {
                    dir: true,
                    mode: 0o755,
                    len: 0,
                }),
                "/work/catalog" => Some(Stat {
                    dir: false,
                    mode: 0o600,
                    len: self.0.bytes.len(),
                }),
                _ => None,
            })
        }
        fn snapshot(&self, p: &str) -> Result<Option<Rc<dyn Pages>>> {
            assert_eq!(p, "/work/catalog");
            Ok(Some(self.0.clone()))
        }
        fn read(&self, _: &str) -> Result<Vec<u8>> {
            panic!("whole file read")
        }
        fn list(&self, _: &str) -> Result<Vec<String>> {
            panic!("unrelated directory scan")
        }
        fn write(&mut self, _: &str, _: &[u8], _: u16) -> Result<()> {
            panic!("snapshot write")
        }
        fn mkdir(&mut self, _: &str, _: u16) -> Result<()> {
            panic!()
        }
        fn chmod(&mut self, _: &str, _: u16) -> Result<()> {
            panic!()
        }
        fn remove(&mut self, _: &str) -> Result<()> {
            panic!()
        }
    }
    let mut db = wagent_native_data::sql::Connection::open_memory().unwrap();
    db.execute_batch("CREATE TABLE t(id INTEGER PRIMARY KEY, large BLOB); INSERT INTO t VALUES (42,zeroblob(1250000));").unwrap();
    let mut fs = View(Rc::new(Source {
        bytes: db.serialize().unwrap(),
        count: Cell::new(0),
    }));
    assert!(fs.0.bytes.len() > MAX_BYTES);
    let mut session = Session::new("/work").unwrap();
    let result = session.run(
        &mut fs,
        &[
            "sqlite3".into(),
            "catalog".into(),
            "select id from t".into(),
        ],
        &[],
    );
    assert_eq!(result.stdout, b"42\n", "{result:?}");
    assert!((1..MAX_BYTES).contains(&fs.0.count.get()));
    fs.0.count.set(0);
    let req = |cmd: &str| NativeRequest {
        v: 1,
        cwd: "/work".into(),
        argv: vec!["sh".into(), "-c".into(), cmd.into()],
        ..Default::default()
    };
    let pin = || protocol::Context {
        snapshot: Some(protocol::Snapshot {
            path: "/work/catalog".into(),
            mode: 0o600,
            pages: fs.0.clone(),
        }),
        ..Default::default()
    };
    let q = invoke_native(req("sqlite3 catalog 'select id from t'"), pin()).unwrap();
    assert_eq!(q.stdout, b"42\n");
    assert!((1..MAX_BYTES).contains(&fs.0.count.get()));
    fs.0.count.set(0);
    let mut request = NativeRequest {
        v: 1, cwd:"/work".into(),
        argv: vec!["python3".into(), "-Bu".into(), "-c".into(),
            "import sqlite3\nd=sqlite3.connect('catalog')\nprint(d.execute('select id from t').fetchone()[0])".into()],
        ..Default::default()
    };
    let q = dispatch_native(request.clone(), pin());
    assert_eq!(q.stdout, b"42\n", "{q:?}");
    assert!((1..MAX_BYTES).contains(&fs.0.count.get()));
    request.argv[3] =
        "import sqlite3\nd=sqlite3.connect('catalog')\nd.execute('delete from t')\nd.commit()"
            .into();
    let denied = dispatch_native(request.clone(), pin());
    assert_ne!(denied.status, 0);
    assert!(denied.writes.is_empty());
    request.argv[3] = "print(open('catalog','rb').read(1))".into();
    fs.0.count.set(0);
    assert_ne!(dispatch_native(request, pin()).status, 0);
    assert_eq!(fs.0.count.get(), 0);
    for cmd in [
        "echo wrong >catalog",
        "rm catalog",
        "chmod 777 catalog",
        "mv catalog changed",
    ] {
        let r = invoke_native(req(cmd), pin()).unwrap();
        assert_ne!(r.status, 0, "{cmd}");
        assert!(r.writes.is_empty() && r.removes.is_empty());
    }
    let denied = session.run(
        &mut fs,
        &["sqlite3".into(), "catalog".into(), "delete from t".into()],
        &[],
    );
    assert_ne!(denied.status, 0);
    let source = Rc::get_mut(&mut fs.0).unwrap();
    source.bytes.fill(b'x');
    // A split line and a split match across a chunk boundary.
    source.bytes[..6].copy_from_slice(b"first\n");
    source.bytes[6..8].copy_from_slice(b"-H");
    source.bytes[32766..32773].copy_from_slice(b"needle\n");
    let size = source.bytes.len();
    source.count.set(0);
    let run = |s: &mut Session, f: &mut View, text: &str| {
        s.run(
            f,
            &text
                .split_whitespace()
                .map(String::from)
                .collect::<Vec<_>>(),
            &[],
        )
    };
    let size_out = run(&mut session, &mut fs, "wc -c catalog");
    assert_eq!(size_out.stdout, format!("{size} catalog\n").as_bytes());
    assert_eq!(fs.0.count.get(), 0);
    let first = run(&mut session, &mut fs, "grep -q first catalog");
    assert_eq!(first.status, 0, "{first:?}");
    assert_eq!(fs.0.count.replace(0), 32768);
    // An option-looking pattern is not a file-label switch. The ordinary
    // buffered path cannot accommodate this revision.
    let literal = run(&mut session, &mut fs, "fgrep -q -e -H catalog");
    assert_eq!(literal.status, 0, "{literal:?}");
    // Its record ends after the split match in the second block.
    assert_eq!(fs.0.count.replace(0), 65536);
    // The last unterminated line itself exceeds the command buffer.
    let limit = run(&mut session, &mut fs, "grep -q absent catalog");
    assert_eq!(limit.status, 2, "{limit:?}");
    assert!(limit.stdout.is_empty());
    assert!((MAX_BYTES..size).contains(&fs.0.count.replace(0)));
    let flag_after = run(&mut session, &mut fs, "grep first catalog -q");
    assert_eq!(flag_after.status, 0, "{flag_after:?}");
    assert_eq!(fs.0.count.replace(0), 32768);
    let split = run(&mut session, &mut fs, "grep -nom1 needle catalog");
    assert_eq!(split.stdout, b"2:needle\n", "{split:?}");
    assert_eq!(fs.0.count.replace(0), 65536);
    assert_eq!(
        run(&mut session, &mut fs, "wc -l catalog").stdout,
        b"2 catalog\n"
    );
    assert_eq!(fs.0.count.get(), size);
}

#[test]
fn staging_leaves_the_shared_cursor_for_non_readers_and_failures() {
    for command in [
        "python3 --version >/dev/null",
        "vim -Nu NONE -es -c 'q!'",
        "grep pattern - deny 2>/dev/null",
    ] {
        let r = sh(&format!(
            "touch deny; chmod 000 deny; printf kept | sh -c \"{command}; cat\""
        ));
        assert_eq!(r["stdout_b64"], B64.encode("kept"), "{command}: {r}");
    }
}

#[test]
fn build_dependencies_come_from_the_invoked_tool() {
    for editor in ["vim", "nvim"] {
        for flags in ["-Nu NONE -es", "-u NONE -i NONE -n -Es"] {
            let r = sh(&format!(
                "touch NONE 'q!' 'w' 'unused'; chmod 000 NONE 'q!' 'w' 'unused'
                 {editor} {flags} -c 'q!' && echo ok"
            ));
            assert_eq!(r["status"], 0, "{r}");
            assert_eq!(r["stdout_b64"], B64.encode("ok\n"));
        }
        let r = sh(&format!(
            "mkdir renamed; echo old >renamed/src; echo before >audit; echo 'q!' >'batch run'
             touch w unused; chmod 000 w unused
             {editor} -Nu NONE -i NONE -es -V1unused -V2audit renamed/src -c w -S 'batch run'"
        ));
        assert_eq!(r["status"], 0, "{r}");
        assert_eq!(
            r["writes"]["/w/renamed/src"]["data_b64"],
            B64.encode("old\n")
        );
        assert_eq!(
            r["writes"]["/w/audit"]["data_b64"],
            B64.encode("before\nsourcing batch run\n")
        );
        let literal = sh(&format!(
            "echo q! >'rc?'; touch rc1; chmod 000 rc1; {editor} -es -S 'rc?'"
        ));
        assert_eq!(literal["status"], 0, "{literal}");
        for operand in [
            "locked -c q!",
            "-S locked",
            "-V2locked -S rc",
            "-c 'source locked'",
        ] {
            let r = sh(&format!(
                "echo q! >rc; echo q! >locked; chmod 000 locked; {editor} -es {operand}"
            ));
            assert_eq!(r["status"], 1, "{editor} {operand}: {r}");
            assert_eq!(r["writes"]["/w/locked"]["mode"], 0);
            assert!(
                String::from_utf8_lossy(&decode(r["stderr_b64"].as_str().unwrap()).unwrap())
                    .contains("Permission denied"),
                "{r}"
            );
        }
    }
    let r = sh(
        "echo 'Goal 8 = 8. Proof. reflexivity. Qed.' >changed.v; echo saved >changed.vo; chmod 400 changed.vo; coqc changed.v",
    );
    assert_eq!(r["status"], 1, "{r}");
    assert_eq!(r["writes"]["/w/changed.vo"]["mode"], 0o400);
    assert_eq!(
        r["writes"]["/w/changed.vo"]["data_b64"],
        B64.encode("saved\n")
    );
}

#[test]
fn staging_does_not_open_build_arguments_as_files() {
    let r = sh(r#"touch 'N=7'; chmod 000 'N=7'
echo 'all:' > Makefile
make N=7; echo $?"#);
    assert_eq!(r["stdout_b64"], B64.encode("0\n"), "{r}");
}

#[test]
fn a_prepared_data_command_only_takes_input_it_uses() {
    // A command supplied on the SQL command line supersedes stdin.
    // Neither an inert dot command in a literal nor a bad option is a file read.
    let r = sh(r#"touch hidden; chmod 000 hidden
printf 'prefix\n.read hidden\n' | sh -c 'read first; sqlite3 :memory: "select 42;"; cat'
sqlite3 :memory: "select 'left
.read hidden
right';"
printf 'select 9;\n' > inner
echo '.read inner' > outer
printf 'skip\n.read outer\n' | sh -c 'read first; sqlite3 :memory:'
grep --invalid-option hidden 2>/dev/null; echo $?"#);
    assert_eq!(
        r["stdout_b64"],
        B64.encode("42\n.read hidden\nleft\n.read hidden\nright\n9\n2\n"),
        "{r}"
    );
    assert_eq!(r["stderr_b64"], "");
    assert_ne!(
        sh("touch hidden; chmod 000 hidden; echo '.read hidden' | sqlite3 :memory:")["status"],
        0
    );
}

#[test]
fn programs_and_patterns_do_not_open_unrelated_files() {
    let out = sh(r#"touch needle 2 key A Z; chmod 000 needle 2 key A Z
printf 'needle\nsecond\n' | grep -m 2 needle
printf A | tr A Z
echo 's/old/new/' > script
echo old | sed -fscript
echo '{}' | jq -r --arg key needle '$key'"#);
    assert_eq!(
        out["stdout_b64"],
        B64.encode("needle\nZnew\nneedle\n"),
        "{out}"
    );
    assert_eq!(out["status"], 0, "{out}");
    assert_ne!(
        sh("touch secret; chmod 000 secret; grep x secret")["status"],
        0
    );
}

#[test]
fn interactive_interpreter_keeps_state_on_its_input_pipe() {
    let out = sh(r#"printf 'x=12\nx+1\n_*2\n' | python3 -iq 2>prompts"#);
    assert_eq!(out["stdout_b64"], B64.encode("13\n26\n"), "{out}");
    assert_eq!(out["status"], 0, "{out}");
}
#[test]
fn console_and_startup_code_share_sparse_inputs_after_combined_flags() {
    let out = sh(r#"printf 41 > seed; echo 'value=1' > extra.py
printf 'import extra\nprint(n+extra.value)\n' | python3 -Biuq -c 'n=int(open("seed").read())' 2>prompts
printf 'print(open("seed").read())\n' | python3 -iq 2>>prompts"#);
    assert_eq!(out["status"], 0, "{out}");
    assert_eq!(out["stdout_b64"], B64.encode("42\n41\n"), "{out}");
}
#[test]
fn typed_paths_from_templates_and_dictionaries_are_sparse() {
    let r = json!({"v":1,"cwd":"/w","argv":["python3","-c",
        "source = {'value':'/d/config.txt'}\nk = 'blue'\nprint(open(source['value']).read(),open(f'/d/color_{k}.txt').read())"],
        "files":{"/d/config.txt":{"data_b64":B64.encode("X"),"mode":420},
        "/d/color_blue.txt":{"data_b64":B64.encode("Y"),"mode":420},
        "/d/unrelated":{"data_b64":"","mode":0}}});
    let o: Value = serde_json::from_slice(&dispatch(&serde_json::to_vec(&r).unwrap())).unwrap();
    assert_eq!(o["stdout_b64"], B64.encode("X Y\n"), "{o}");
}
#[test]
fn relative_configuration_files_are_scoped_to_cwd() {
    let req = json!({"v":1,"cwd":"/w","argv":["python3","-c",
        "paths = ['first.dat', 'rows/second.dat']\nfor f in paths:\n    print(open(f).read())"],
        "files":{"/w/first.dat":{"data_b64":B64.encode("L"),"mode":420},
        "/w/rows/second.dat":{"data_b64":B64.encode("R"),"mode":420},
        "/w/unrelated.dat":{"data_b64":"","mode":0}}});
    let o: Value = serde_json::from_slice(&dispatch(&serde_json::to_vec(&req).unwrap())).unwrap();
    assert_eq!(o["stdout_b64"], B64.encode("L\nR\n"), "{o}");
}
#[test]
fn stateless_shell_rejects_unavailable_jobs() {
    for command in ["true &", "jobs", "wait 2", "kill -INT 5", "ps -ef"] {
        assert_ne!(sh(command)["status"], 0, "{command}");
    }
}
#[test]
fn build_from_sparse_prerequisites_and_execute_only_checked_programs() {
    for input in [-9, 15] {
        let result = sh(&format!(
            "cat >Makefile <<'EOF'\ncalc: calc.f90\n\tgfortran -o $@ $<\nEOF\ncat >calc.f90 <<'EOF'\nprogram calc\ninteger x\nread(*,*) x\nprint '(I0)',x*4\nend program\nEOF\nmake >/dev/null && echo {input} | ./calc"
        ));
        assert_eq!(
            result["status"],
            0,
            "{:?}",
            decode(result["stderr_b64"].as_str().unwrap())
        );
        assert_eq!(result["stdout_b64"], B64.encode(format!("{}\n", input * 4)));
        assert_ne!(
            result["writes"]["/w/calc"]["mode"].as_u64().unwrap() & 0o100,
            0
        );
    }
    let req = json!({"v":1,"cwd":"/w","argv":["bash","-c","./binary"],"files":{
        "/w/binary":{"mode":493, "data_b64":B64.encode(b"\x7fELF\xff\x00")}}});
    let result: Value =
        serde_json::from_slice(&dispatch(&serde_json::to_vec(&req).unwrap())).unwrap();
    assert_eq!(result["status"], 126);
}
#[test]
fn filters_and_codecs_share_command_lookup() {
    let r = sh("echo '{\"name\":\"Zoe\"}' | jq -r .name | gzip -c | gunzip -c | base64");
    assert_eq!(r["status"], 0, "{r}");
    assert_eq!(r["stdout_b64"], B64.encode("Wm9lCg==\n"), "{r}");
}
#[test]
fn data_package_processes_binary_pipes_and_edits() {
    let result = sh(
        "printf 'x\\nY\\nxy\\n' > values; sed -i 's/x/X/g' values; grep -n X values | tail -1 | tr a-z A-Z",
    );
    assert_eq!(result["stdout_b64"], B64.encode("3:XY\n"), "{result}");
    assert_eq!(
        result["writes"]["/w/values"]["data_b64"],
        B64.encode("X\nY\nXy\n")
    );
    assert_eq!(sh("grep -n missing start")["status"], 1);
}
#[test]
fn proof_package_checks_native_objects_and_rejects_false_claims() {
    let ok = sh("echo 'Goal 7 = 7. Proof. reflexivity. Qed.' > num.v; coqc num.v && coqchk num.vo");
    assert_eq!(ok["status"], 0, "{ok}");
    assert_eq!(ok["writes"]["/w/num.vo"]["mode"], 420);
    let bad = sh("echo 'Goal 7 = 6. Proof. reflexivity. Qed.' > num.v; coqc num.v");
    assert_ne!(bad["status"], 0);
    assert!(bad["writes"].get("/w/num.vo").is_none());
}
#[test]
fn sparse_python_tree_walks_keep_siblings_private_and_remove_children_first() {
    let run = |code: &str| {
        dispatch_native(
            NativeRequest {
                v: 1,
                cwd: "/w".into(),
                argv: vec!["python3".into(), "-c".into(), code.into()],
                files: [
                    ("top/mid/a.txt", 0o644),
                    ("top/.hidden", 0o600),
                    ("toplevel/unrelated", 0),
                ]
                .into_iter()
                .map(|(name, mode)| {
                    (
                        format!("/w/{name}"),
                        NativeFile {
                            mode,
                            data: b"hi".to_vec(),
                        },
                    )
                })
                .collect(),
                ..Default::default()
            },
            Default::default(),
        )
    };
    let read = run(
        "from pathlib import Path\np=Path('top')\nfor f in p.rglob('*.txt'):\n    print(f.read_text())",
    );
    assert_eq!(read.status, 0, "{read:?}");
    assert_eq!(read.stdout, b"hi\n");
    let denied = run("from pathlib import Path\nPath('top').rmdir()");
    assert_ne!(denied.status, 0);
    assert!(denied.removes.is_empty());
    for source in [
        "import shutil\nfolder='top'\nshutil.rmtree(folder)",
        "from pathlib import Path\nimport shutil\nshutil.rmtree(Path('top'))",
    ] {
        let removed = run(source);
        assert_eq!(removed.status, 0, "{removed:?}");
        assert_eq!(
            removed.removes,
            ["/w/top/.hidden", "/w/top/mid/a.txt", "/w/top/mid", "/w/top"]
        );
    }
    let blocked = sh(
        "mkdir -p x/n; echo z >x/n/f; chmod 000 x/n; python3 -c 'import shutil; shutil.rmtree(\"x\")'",
    );
    assert_ne!(blocked["status"], 0);
    assert_eq!(blocked["removes"], json!([]));
}
#[test]
fn python_site_follows_home_across_working_directories() {
    let r = sh(r#"mkdir private src other
export HOME=/w/private
cd src
pip install -q numpy
echo $?
cd ../other
python3 -c 'import numpy; print(numpy.__file__)'
python3 -S -c 'import numpy; print(numpy.__version__)'
export HOME=/w/other
python3 -c 'import numpy; print(numpy.__version__)'
ls -A ../src"#);
    assert_eq!(r["stderr_b64"], "", "{r}");
    assert_eq!(
        r["stdout_b64"],
        B64.encode(
            "0\n/w/private/.native/site-packages/numpy/__init__.py\nnative-subset\nnative-subset\n"
        )
    );
    assert!(
        !r["mkdirs"]
            .as_object()
            .unwrap()
            .keys()
            .any(|p| p.starts_with("/w/src/"))
    );
}

#[test]
fn python_site_rejects_denied_and_occupied_destinations_without_touching_neighbors() {
    let r = sh(r#"mkdir -p locked user/.native/site-packages/numpy
chmod 555 locked
echo original >user/.native/site-packages/numpy/__init__.py
echo kept >user/.native-other
export HOME=/w/locked
pip install -q numpy 2>/dev/null
echo $?
export HOME=/w/user
pip install -q pandas 2>/dev/null
echo $?
cat user/.native/site-packages/numpy/__init__.py user/.native-other
ls -1 user/.native/site-packages"#);
    assert_eq!(
        r["stdout_b64"],
        B64.encode("1\n1\noriginal\nkept\nnumpy\n"),
        "{r}"
    );
    assert_eq!(r["writes"].as_object().unwrap().len(), 2);
    assert!(r["mkdirs"].get("/w/locked/.native").is_none());
}

#[test]
fn python_site_respects_explicit_targets_and_existing_parents() {
    let r = sh(r#"mkdir -p cache/packages sibling
export HOME=/w/cache PIP_TARGET=sibling
pip3 install -q numpy
echo $?
python3 -m pip install -q --target cache/packages/sub numpy
echo $?
ls -1 cache/packages/sub/numpy sibling/numpy"#);
    assert_eq!(r["stderr_b64"], "", "{r}");
    assert_eq!(
        r["stdout_b64"],
        B64.encode("0\n0\ncache/packages/sub/numpy:\n__init__.py\n\nsibling/numpy:\n__init__.py\n")
    );
    assert!(r["mkdirs"].get("/w/cache/.native").is_none());
}

#[test]
fn python_cleanup_uses_evaluated_paths_in_a_later_process() {
    let r = sh(r#"mkdir -p keep cache/nested cache2 spare
printf x >cache/nested/.hidden
chmod 000 cache/nested/.hidden
printf y >cache2/sibling
python3 - <<'PY'
import os, shutil
for name in ['ca' + 'che', 'nonexistent']:
    if os.path.isdir(name):
        shutil.rmtree(name)
        print(os.path.exists(name))
os.rmdir('spare')
PY
echo $?
ls -1
cat cache2/sibling"#);
    assert_eq!(
        r["stdout_b64"],
        B64.encode("False\n0\ncache2\nkeep\nstart\ny"),
        "{r}"
    );
    assert_eq!(r["stderr_b64"], "");
    assert_eq!(r["mkdirs"], json!({"/w/cache2":493,"/w/keep":493}));
    assert_eq!(r["writes"].as_object().unwrap().len(), 1);
}
#[test]
fn python_cleanup_respects_local_changes_and_recreated_names() {
    let r = sh(r#"mkdir -p old/n spare; touch old/n/a
python3 - <<'PY'
from pathlib import Path
import os, shutil
name = 'o' + 'ld'
shutil.rmtree(name)
os.makedirs(name + '/n')
print(os.path.exists(name + '/n/a'))
open(name + '/n/b','w').close()
try:
    os.rmdir(name)
except OSError:
    print('nonempty')
Path('spare').rmdir()
PY
echo $?
ls -1 old/n"#);
    assert_eq!(
        r["stdout_b64"],
        B64.encode("False\nnonempty\n0\nb\n"),
        "{r}"
    );
    assert_eq!(r["stderr_b64"], "");
    assert_eq!(r["mkdirs"], json!({"/w/old":493,"/w/old/n":493}));
}
#[test]
fn python_cleanup_does_not_remove_siblings_on_failure() {
    let r = sh(r#"mkdir -p tree/a tree/z
touch tree/a/f tree/z/g
chmod 555 tree/a
python3 - <<'PY'
import os, shutil
root = 'tr' + 'ee'
try:
    shutil.rmtree(root)
except PermissionError:
    print('protected')
shutil.rmtree(root, ignore_errors=True)
try:
    os.rmdir(root)
except OSError:
    print('kept')
PY
ls -1 tree/a tree/z"#);
    assert_eq!(r["stderr_b64"], "", "{r}");
    assert_eq!(
        r["stdout_b64"],
        B64.encode("protected\nkept\ntree/a:\nf\n\ntree/z:\ng\n"),
        "{r}"
    );
}
#[test]
fn python_cleanup_checks_search_before_dotdot_and_preserves_new_children() {
    let r = sh(r#"mkdir -p dir/lower locked
chmod 000 locked
touch dir/lower/old
python3 - <<'PY'
import os, shutil
from pathlib import Path
p = 'd' + 'ir'
shutil.rmtree('locked/../dir',ignore_errors=True)
shutil.rmtree(p+'/.',ignore_errors=True)
print(Path(p).is_dir(),os.path.isfile(p+'/lower/old'))
os.makedirs(p,exist_ok=True)
shutil.rmtree(p)
os.mkdir(p)
os.mkdir(p+'/empty')
PY
echo $?
ls -1 dir"#);
    assert_eq!(r["stderr_b64"], "", "{r}");
    assert_eq!(r["stdout_b64"], B64.encode("True True\n0\nempty\n"), "{r}");
    assert_eq!(
        r["mkdirs"],
        json!({"/w/dir":493, "/w/dir/empty":493, "/w/locked":0})
    );
}

#[test]
fn python_cleanup_rejects_nonempty_rmdir_and_skips_unexecuted_trees() {
    let r = sh(r#"mkdir -p saved/n; touch saved/n/f; chmod 000 saved/n
python3 - <<'PY'
import os,shutil
if False:
    shutil.rmtree('saved')
try:
    os.rmdir('saved')
except FileNotFoundError:
    print('missing')
except OSError:
    print('not empty')
PY
echo $?"#);
    assert_eq!(r["stderr_b64"], "", "{r}");
    assert_eq!(r["stdout_b64"], B64.encode("not empty\n0\n"), "{r}");
    assert_eq!(r["mkdirs"], json!({"/w/saved":493,"/w/saved/n":0}));
    assert!(r["writes"].get("/w/saved/n/f").is_some());
}
#[test]
fn python_cleanup_removes_sparse_files_even_after_a_local_overwrite() {
    let r = sh(r#"mkdir -p box/sub
echo old >box/sub/prior
python3 - <<'PY'
import os,shutil
base='box/sub'
os.makedirs(base, exist_ok=True)
for leaf in ['prior','fresh']:
    open(base+'/'+leaf,'w').close()
shutil.rmtree('box')
PY
echo $?
ls -1"#);
    assert_eq!(r["stderr_b64"], "", "{r}");
    assert_eq!(r["stdout_b64"], B64.encode("0\nstart\n"), "{r}");
    assert_eq!(r["mkdirs"], json!({}));
    assert_eq!(r["writes"], json!({}));
}

#[test]
fn computed_python_names_use_the_actual_parent_without_reading_a_prefix_file() {
    let ok = sh(
        r#"mkdir spool; echo untouched >spool/entry; chmod 000 spool/entry; python3 -c 'n=19
with open("spool/entry"+str(n),"wb") as f: f.write(b"ok")
with open(f"spool/other{n}","w") as f: f.write("done")'"#,
    );
    assert_eq!(ok["status"], 0, "{ok}");
    assert_eq!(
        ok["writes"]["/w/spool/entry19"]["data_b64"],
        B64.encode("ok")
    );
    assert_eq!(
        ok["writes"]["/w/spool/other19"]["data_b64"],
        B64.encode("done")
    );
    for (path, mode) in [("dir", "500"), ("nest/dir", "000")] {
        let denied = sh(&format!(
            r#"mkdir -p {path}; chmod {mode} {path}; python3 -c 'open("{path}/item"+str(2),"w")'"#
        ));
        assert_eq!(denied["status"], 1, "{denied}");
        let err = decode(denied["stderr_b64"].as_str().unwrap()).unwrap();
        assert!(err.starts_with(b"PermissionError:"), "{denied}");
        assert_eq!(denied["writes"], json!({}));
    }
    let absent = sh(r#"python3 -c 'open("missing/item"+str(2),"w")'"#);
    let err = decode(absent["stderr_b64"].as_str().unwrap()).unwrap();
    assert!(err.starts_with(b"FileNotFoundError:"), "{absent}");
}

#[test]
fn pathlib_joins_stage_only_the_named_file_in_each_directory() {
    let script = r#"from pathlib import Path
root = Path('/w')
folder = root / "sample"
print((folder / "one.txt").read_text())
folder = root / 'empty'
print((folder / "two.txt").read_text())"#;
    let r = json!({"v":1,"cwd":"/w","argv":["python3","-c",script],
    "files":{
      "/w/sample/one.txt":{"mode":420,"data_b64":B64.encode("ok")},
      "/w/empty/two.txt":{"mode":420,"data_b64":B64.encode("next")},
      "/w/one.txt":{"mode":420,"data_b64":B64.encode("wrong")},
      "/w/empty/other.txt":{"mode":0,"data_b64":B64.encode("hidden")}
    }});
    let resp: Response =
        serde_json::from_slice(&dispatch(&serde_json::to_vec(&r).unwrap())).unwrap();
    assert_eq!(
        resp.status,
        0,
        "{}",
        String::from_utf8_lossy(&decode(&resp.stderr_b64).unwrap())
    );
    assert_eq!(decode(&resp.stdout_b64).unwrap(), b"ok\nnext\n");
}

#[test]
fn sparse_python_packages_follow_relative_imports_with_a_bounded_read_set() {
    let s = r#"mkdir -p src/eval/sub
        echo 'seed=7' > src/eval/__init__.py
        echo 'from .sub import worker' > src/eval/__main__.py
        echo 'print(worker.total)' >> src/eval/__main__.py
        echo '' > src/eval/sub/__init__.py
        echo 'from .. import seed' > src/eval/sub/worker.py
        echo 'total=seed+int(open("input").read())' >> src/eval/sub/worker.py
        echo '12' > input
        echo unused > src/eval/sub/untouched.py
        chmod 000 src/eval/sub/untouched.py
        export PYTHONPATH=src
        python3 -B -m eval"#;
    let r = sh(s);
    assert_eq!(r["status"], 0, "{r}");
    assert_eq!(r["stdout_b64"], B64.encode("19\n"));
    assert_ne!(sh(&s.replace("-B", "-E"))["status"], 0);
}
#[test]
fn language_graph_reads_only_authorized_workspace_data_and_pipes_to_optimizer() {
    let program = r#"mkdir facts; echo '@prefix p: <urn:products:> . p:a p:owner p:alice . p:b p:owner p:bob .' > facts/items.ttl
cat > count.py <<'PY'
import rdflib
g = rdflib.Graph()
g.parse('facts/items.ttl', format='ttl')
print(len(g.query('SELECT ?item WHERE { ?item p:owner ?user . }')))
PY
cat > allocate.py <<'PY'
import cvxpy as cp
n = int(input())
x = cp.Variable(n)
problem = cp.Problem(cp.Minimize(cp.sum_squares(x)), [cp.sum(x) == 7, x >= 0])
problem.solve()
assert abs(x.value[0] - 7 / n) < 1e-7
print(n)
PY
set -o pipefail
python3 count.py | python3 allocate.py >result && cat result"#;
    for (data, expected) in [
        (program.to_string(), "2\n"),
        (program.replace("p:b p:owner", "p:b p:other"), "1\n"),
    ] {
        let r = sh(&data);
        assert_eq!(r["status"], 0, "{r}");
        assert_eq!(r["stdout_b64"], B64.encode(expected));
        assert_eq!(r["writes"]["/w/result"]["data_b64"], B64.encode(expected));
    }
    let r = sh(&program.replace(
        "set -o pipefail",
        "chmod 000 facts/items.ttl; set -o pipefail",
    ));
    assert_ne!(r["status"], 0);
    assert_eq!(r["writes"]["/w/result"]["data_b64"], "");
}
#[test]
fn language_package_runs_through_dispatch_and_shell() {
    let src = "print(open('source').read().strip())";
    let mut r = json!({"v":1,"cwd":"/w","argv":["python3","-B","-c",src],
        "files":{"/w/source":{"data_b64":B64.encode("alpha\n"),"mode":420},
        "/w/unrelated":{"data_b64":"","mode":0}}});
    let bytes = serde_json::to_vec(&r).unwrap();
    assert!(invoke(&bytes).is_none());
    let reply = |v: &Value| {
        serde_json::from_slice::<Value>(&dispatch(&serde_json::to_vec(v).unwrap())).unwrap()
    };
    let o = reply(&r);
    assert_eq!(o["stdout_b64"], B64.encode("alpha\n"), "{o}");
    r["argv"] = json!([
        "bash",
        "-c",
        "command -v python3 && /usr/bin/python3 -c 'print(7*9)' > product; cat product"
    ]);
    assert_eq!(
        reply(&r)["stdout_b64"],
        B64.encode("/usr/bin/python3\n63\n")
    );
    r["argv"] = json!(["python", "-c", "import module_that_does_not_exist"]);
    assert_ne!(reply(&r)["status"], 0);
}
#[test]
fn wire_checks_ownership_version_encoding_and_ancestors() {
    fn run(r: Value) -> Response {
        let bytes = serde_json::to_vec(&r).unwrap();
        serde_json::from_slice(&dispatch(&bytes)).unwrap()
    }
    let mut req = json!({"v":1,"cwd":"/w","argv":["cat"],"stdin_b64":"AP8="});
    let ok = run(req.clone());
    assert_eq!((ok.status, ok.stdout_b64.as_str()), (0, "AP8="));
    for bad in ["AP8", "AP9=", "====", "%%=="] {
        req["stdin_b64"] = json!(bad);
        assert_eq!(run(req.clone()).status, 2);
    }
    req["stdin_b64"] = json!("");
    req["files"] = json!({"/a/../b":{"mode":420,"data_b64":""}});
    assert_eq!(run(req.clone()).status, 2);
    req["files"] = json!({});
    req["v"] = json!(2);
    assert_eq!(run(req.clone()).status, 2);
    req["v"] = json!(1);
    req["argv"] = json!(["not-installed"]);
    assert_eq!(invoke(&serde_json::to_vec(&req).unwrap()), None);
    assert_eq!(run(req).status, 127);
}

#[test]
fn wire_environment_cannot_claim_process_identity() {
    let request = json!({"v":1,"argv":["python3","-c","import os; print(os.getpid())"],
                         "cwd":"/w","env":{"PID":"2","PPID":"1"},"pid":2});
    let r: Value =
        serde_json::from_slice(&dispatch(&serde_json::to_vec(&request).unwrap())).unwrap();
    assert_ne!(r["status"], 0);
    assert_eq!(r["stdout_b64"], "");
    assert!(
        String::from_utf8(decode(r["stderr_b64"].as_str().unwrap()).unwrap())
            .unwrap()
            .contains("process identity unavailable")
    );
}

#[test]
fn nested_timer_handles_early_wake_interrupt_and_overflow() {
    use core::cell::Cell;
    struct Clock(Cell<u64>);
    impl Timer for Clock {
        fn now_ns(&self) -> u64 {
            self.0.get()
        }
        fn wait_until_ns(&self, deadline: u64) {
            assert_eq!(deadline, 110);
            self.0.set(self.0.get() + 5);
        }
    }
    let clock = Clock(Cell::new(100));
    assert!(!shell::sleep_until(&clock, 10, || clock.now_ns() >= 105).unwrap());
    assert_eq!(clock.now_ns(), 105);
    clock.0.set(100);
    assert!(shell::sleep_until(&clock, 10, || false).unwrap());
    assert_eq!(clock.now_ns(), 110);
    assert!(shell::sleep_until(&clock, u64::MAX, || false).is_err());
}
#[test]
fn waiting_for_a_child_keeps_expansions_and_redirects_across_suspension() {
    let mut fs = Memory::default();
    fs.load(&mut NativeRequest {
        cwd: "/w".into(),
        ..Default::default()
    })
    .unwrap();
    fs.child = Some((42, false));
    let script = Script::new(
        Session::new("/w").unwrap(),
        "echo prefix; if true; then wait $(echo once >>log; echo 42) >out && cat out; fi; cat log",
    )
    .unwrap();
    let Step::Sleep {
        mut script,
        nanoseconds,
    } = script.advance(&mut fs)
    else {
        panic!()
    };
    assert_eq!(nanoseconds, 500);
    assert_eq!(script.waiting_for_child(), Some(Some(42)));
    assert_eq!(script.take_output().stdout, b"prefix\n");
    assert!(fs.read("/w/out").unwrap().is_empty());
    fs.child = Some((42, true));
    let Step::Done(_, out) = script.advance(&mut fs) else {
        panic!()
    };
    assert_eq!(out.status, 0);
    assert_eq!(out.stdout, b"childonce\n");
}

#[test]
fn boxed_worker_resumes_the_same_script_and_session_after_sleep() {
    let mut fs = Memory::default();
    fs.load(&mut NativeRequest {
        cwd: "/w".into(),
        ..Default::default()
    })
    .unwrap();
    let script = alloc::boxed::Box::new(Script::new(
        Session::new("/w").unwrap(),
        "export N=19; echo before >> calls; sleep 0.001; python3 -Bc 'import os; print(os.getenv(\"N\"))'; cat calls",
    ).unwrap());
    let Step::Sleep {
        script,
        nanoseconds,
    } = script.advance_boxed(&mut fs)
    else {
        panic!()
    };
    assert_eq!(nanoseconds, 1_000_000);
    let Step::Done(session, out) = script.advance_boxed(&mut fs) else {
        panic!()
    };
    assert_eq!(session.env["N"], "19");
    assert_eq!(out.status, 0);
    assert_eq!(out.stdout, b"19\nbefore\n");
}

#[test]
fn scheduler_parks_before_side_effects_and_resumes_once() {
    let mut fs = Memory::default();
    fs.load(&mut NativeRequest {
        cwd: "/w".into(),
        ..Default::default()
    })
    .unwrap();
    let session = Session::new("/w").unwrap();
    let s = Script::new(
        session,
        "echo start >> log; if true; then sleep 1 .02m && echo ok >>log; fi; sleep .05; cat log",
    )
    .unwrap();
    let Step::Sleep {
        script,
        nanoseconds,
    } = s.advance(&mut fs)
    else {
        panic!()
    };
    assert_eq!(nanoseconds, 2_200_000_000);
    assert_eq!(fs.read("/w/log").unwrap(), b"start\n");
    let Step::Sleep {
        script,
        nanoseconds,
    } = script.advance(&mut fs)
    else {
        panic!()
    };
    assert_eq!(nanoseconds, 50_000_000);
    let Step::Done(_, o) = script.advance(&mut fs) else {
        panic!()
    };
    assert_eq!(o.stdout, b"start\nok\n");
    for src in ["sleep -2", "sleep 12345678901234567890d", "sleep 1"] {
        assert_ne!(sh(src)["status"], 0);
    }
}
#[test]
fn guest_merges_at_command_boundaries_but_preserves_captures_and_redirections() {
    let mut fs = Memory::default();
    fs.load(&mut NativeRequest {
        cwd: "/w".into(),
        ..Default::default()
    })
    .unwrap();
    let s = Script::new(
        Session::new("/w").unwrap(),
        r#"
        echo first >&2; echo second
        x=$(echo diagnostic >&2; echo value); echo "$x"
        sh -c 'echo nested >&2; echo result' | cat
        sh -c 'echo A >&2; echo B' >both 2>&1; cat both
        for i in 1 2; do echo err$i >&2; echo ok$i; done
        echo hidden 2>err >&2; echo visible; cat err
    "#,
    )
    .unwrap()
    .with_combined_output();
    let Step::Done(_, o) = s.advance(&mut fs) else {
        panic!()
    };
    assert_eq!(o.status, 0);
    assert!(o.stderr.is_empty());
    assert_eq!(o.stdout, b"first\nsecond\ndiagnostic\nvalue\nnested\nresult\nA\nB\nerr1\nok1\nerr2\nok2\nvisible\nhidden\n");
}
#[test]
fn sleep_releases_each_output_chunk_once() {
    let mut fs = Memory::default();
    fs.load(&mut NativeRequest {
        cwd: "/w".into(),
        ..Default::default()
    })
    .unwrap();
    let script = Script::new(Session::new("/w").unwrap(), "echo head; sleep 1; echo tail").unwrap();
    let Step::Sleep { mut script, .. } = script.advance(&mut fs) else {
        panic!()
    };
    assert_eq!(script.take_output().stdout, b"head\n");
    assert!(script.take_output().stdout.is_empty());
    let Step::Done(_, done) = script.advance(&mut fs) else {
        panic!()
    };
    assert_eq!(done.stdout, b"tail\n");
}
#[test]
fn loops_and_file_filters() {
    let r = sh(
        "set -eu; for f in 'file a' fileB; do echo ok > \"$f\"; done; find . -name 'file*' -size 3c; if false; then exit 1; fi",
    );
    assert_eq!(r["status"], 0, "{r}");
    assert_eq!(r["stdout_b64"], B64.encode("./file a\n./fileB\n"));
    assert_eq!(
        sh("echo \"${X:-safe}\"; umask 077; touch secret")["writes"]["/w/secret"]["mode"],
        384
    );
    assert_ne!(sh("for i in a b; do echo \"$i\"")["status"], 0);
}
#[test]
fn find_short_circuits_and_rejects_incomplete_expressions() {
    let r = sh(r#"mkdir d; touch d/aa d/bb; chmod 750 d/aa
        find d -type d -o \( -perm /111 -a -perm -700 \) -print0"#);
    assert_eq!(r["status"], 0, "{r}");
    assert_eq!(r["stdout_b64"], B64.encode(b"d/aa\0"));
    assert_eq!(
        sh("find . -name . -maxdepth 0")["stdout_b64"],
        B64.encode(".\n")
    );
    for src in [
        "find . -type f -o",
        "find . -o -print",
        "find . -type f -a -o -print",
        "find . -size ++2c",
        "find . !",
        "find . -type f -o -unknown",
    ] {
        assert_ne!(sh(src)["status"], 0, "{src}");
    }
}
#[test]
fn directory_expansion_skips_inaccessible_branches_and_respects_quoted_stars() {
    let r = sh(
        r#"mkdir -p db1/sub db2/sub 'db*'/sub; touch db1/sub/a db2/sub/b 'db*'/sub/c
        chmod 000 db2
        printf '%s\n' db?/sub/* db"*"/s*/c db2/*/* /w/db?/sub/a db?/missing"#,
    );
    assert_eq!(r["status"], 0, "{r}");
    assert_eq!(
        r["stdout_b64"],
        B64.encode("db*/sub/c\ndb1/sub/a\ndb*/sub/c\ndb2/*/*\n/w/db1/sub/a\ndb?/missing\n")
    );
}
#[test]
fn files_and_wildcards() {
    let r =
        sh("mkdir a && cp start a/x && mv a/x a/y && cat a/* && find . -name y -type f && rm -r a");
    assert_eq!(r["status"], 0, "{r}");
    assert_eq!(
        r["stdout_b64"],
        B64.encode("#!/bin/bash\necho \"$V\"./a/y\n")
    );
    assert_ne!(sh("rm -rf /")["status"], 0);
    assert_ne!(sh("mkdir sub; cp start sub; rmdir sub")["status"], 0);
}
#[test]
fn append_admits_write_only_files_and_fails_before_the_producer() {
    let r = sh(
        "echo prefix > log; chmod 200 log; echo suffix >> log; chmod 400 log; touch wrong >> log; echo $?; >> empty; cat log",
    );
    assert_eq!(r["stdout_b64"], B64.encode("1\nprefix\nsuffix\n"), "{r}");
    assert!(r["writes"].get("/w/wrong").is_none());
    assert_eq!(r["writes"]["/w/log"]["mode"], 0o400);
    assert_eq!(r["writes"]["/w/empty"]["data_b64"], "");
}
#[test]
fn skipped_pipeline_never_enters_compound_stages_or_opens_their_redirects() {
    let r = sh("false && echo a | while read v; do echo wrong >ignored; done || echo ok");
    assert_eq!(r["writes"], json!({}));
    assert_eq!(r["stdout_b64"], B64.encode("ok\n"));
    let r = sh("echo keep >result; true || cat | if true; then echo bad; fi >result; cat result");
    assert_eq!(r["stdout_b64"], B64.encode("keep\n"));
    let r =
        sh("echo ready >result; while true; do echo wrong >result; done <missing || cat result");
    assert_eq!(r["stdout_b64"], B64.encode("ready\n"));
}
#[test]
fn rejected_assignment_does_not_poison_the_session_or_export_private_data() {
    let mut session = Session::new("/").unwrap();
    session.assign("a", "preserved".into()).unwrap();
    assert!(session.assign("a", "b".repeat(MAX_BYTES)).is_err());
    assert_eq!(session.value("a").unwrap(), "preserved");
    assert!(session.check_variables().is_ok());
    let r = sh(
        r#"x=private; export y=visible; python3 -c 'import os; print(os.getenv("x","absent")); print(os.getenv("y"))' "#,
    );
    assert_eq!(r["stdout_b64"], B64.encode("absent\nvisible\n"));
}
#[test]
fn local_bindings_are_private_to_the_current_shell() {
    let r = sh(r#"secret=private; bash -c 'echo "<$secret>"'; echo "$secret" "#);
    assert_eq!(r["stdout_b64"], B64.encode("<>\nprivate\n"));
    let r = sh(r#"name=before; name=temp name=next bash -c 'echo "$name"'; echo "$name" "#);
    assert_eq!(r["stdout_b64"], B64.encode("next\nbefore\n"));
    let r = sh(r#"set -u; echo "$missing"; echo wrong >unexpected"#);
    assert_ne!(r["status"], 0);
    assert_eq!(r["writes"], json!({}));
}
#[test]
fn expansion_limits_and_quoting_errors_are_explicit() {
    for cmd in [
        "echo before >unexpected; echo `not-closed",
        "IFS=α; x=aαb; echo $x >unexpected",
        "echo $(echo $(echo $(echo $(echo $(echo $(echo $(echo $(echo depth))))))))) >unexpected",
    ] {
        let r = sh(cmd);
        assert_ne!(r["status"], 0, "{cmd}");
        assert_eq!(r["writes"], json!({}));
    }
    let src = format!(
        "IFS=:; x='{}'; printf '%s' $x >unexpected",
        ":".repeat(MAX_ARGS + 1)
    );
    let r = sh(&src);
    assert_ne!(r["status"], 0);
    assert_eq!(r["writes"], json!({}));
}
#[test]
fn descriptors_and_pipe_status() {
    let r = sh("echo notice >&2; cat nope 2>&1 >tmp; cat tmp");
    assert_eq!(r["stderr_b64"], B64.encode("notice\n"));
    assert!(!r["stdout_b64"].as_str().unwrap().is_empty());
    assert_eq!(sh("set -euo pipefail; false | cat; echo bad")["status"], 1);
    assert_eq!(
        sh("exit 9 | true; printf done")["stdout_b64"],
        B64.encode("done")
    );
}
fn sh(cmd: &str) -> Value {
    let req = json!({"v":1,"argv":["sh","-c",cmd],"cwd":"/w","env":{"V":"two words"},"files":{"/w/start":{"mode":420,"data_b64":B64.encode("#!/bin/bash\necho \"$V\"")}}});
    serde_json::from_slice(&dispatch(&serde_json::to_vec(&req).unwrap())).unwrap()
}
#[test]
fn directory_setgid_survives_chmod_and_is_inherited_only_at_creation() {
    let r = sh("umask 077; mkdir d; chmod 2775 d; mkdir -p d/a/b; touch d/file; \
                test -g d/a/b && test ! -g d/file && chmod 0755 d && test -g d && \
                chmod g-s d && mkdir d/c && test ! -g d/c && chmod g+s d/c");
    assert_eq!(r["status"], 0, "{r}");
    assert_eq!(r["mkdirs"], json!({"/w/d":0o755, "/w/d/a":0o2700,
                                  "/w/d/a/b":0o2700, "/w/d/c":0o2700}));
    assert_eq!(r["writes"]["/w/d/file"]["mode"], 0o600);
    let r = sh("mkdir d && chmod g+s d && chmod 00755 d && mkdir d/child");
    assert_eq!(r["status"], 0);
    assert_eq!(r["mkdirs"]["/w/d/child"], 0o755);
    for mode in ["2577", "2477"] {
        let r = sh(&format!("mkdir d; chmod {mode} d; mkdir d/no"));
        assert_ne!(r["status"], 0);
        assert!(r["mkdirs"].get("/w/d/no").is_none());
    }
}

#[test]
fn path_lookups_preserve_intermediate_permissions_and_directory_requirements() {
    for cmd in [
        "rm -f start/",
        "rm start/.",
        "cat start/",
        "touch missing/",
        "chmod 700 start/.",
        "echo bad > missing/../start",
        "echo bad > start/../start",
        "mkdir d; chmod 000 d; echo bad > d/../start",
        "mkdir d; chmod 000 d; mkdir -p d/../skipped",
        "mkdir d; chmod 000 d; chmod +x start; PATH=d/..; command -v start",
        "mkdir d; chmod 000 d; chmod +x start; PATH=d/..; start",
        "mkdir .",
    ] {
        let r = sh(cmd);
        assert_ne!(r["status"], 0, "{cmd}");
        assert_eq!(r["removes"], json!([]), "{cmd}");
        assert!(r["mkdirs"].get("/w/skipped").is_none(), "{cmd}");
        assert!(r["writes"].get("/w/missing").is_none(), "{cmd}");
        if !cmd.contains("chmod +x") {
            assert!(r["writes"].get("/w/start").is_none(), "{cmd}");
        }
    }
    let r =
        sh("umask 777; mkdir -p first/deep/../../peer/ && test ! -f start/ && test ! -e absent/x");
    assert_eq!(r["status"], 0);
    assert_eq!(
        r["mkdirs"],
        json!({"/w/first":0o300, "/w/first/deep":0o300, "/w/peer":0})
    );
}

#[test]
fn python_selection_preserves_attached_options_and_package_boundaries() {
    let result = sh(r#"mkdir -p x/pkg y/pkg
touch x/pkg/__init__.py y/pkg/private.py
chmod 000 y/pkg/private.py
echo 'value=37' > x/pkg/source.py
echo 'print(51)' > ./-script
echo 'print(29)' > x/driver.py
export PYTHONPATH=x:y
python3 -Bc'from pkg import source; print(source.value)' &&
python3 -Bm driver &&
python3 -- -script &&
python3 -Bc 'try:
    import pkg.private
except ModuleNotFoundError:
    print("missing")'"#);
    assert_eq!(result["status"], 0, "{result}");
    assert_eq!(result["stdout_b64"], B64.encode("37\n29\n51\nmissing\n"));
    let result = sh("python3 -Bc");
    assert_ne!(result["status"], 0, "{result}");
    assert_ne!(result["stderr_b64"], "");
}

#[test]
fn prefetch_preserves_interpreter_startup_errors_and_opaque_arguments() {
    for cmd in [
        "python3 missing.py ignored",
        "python3 ignored",
        "python3 folder ignored",
    ] {
        let out = sh(&format!(
            "mkdir folder; echo 'print(99)' >ignored; chmod 000 ignored; {cmd}"
        ));
        let err = decode(out["stderr_b64"].as_str().unwrap()).unwrap();
        assert_eq!(out["status"], 2, "{cmd}: {out}");
        assert!(err.starts_with(b"python3: can't open file"), "{cmd}");
        assert_eq!(out["stdout_b64"], "");
    }
    let out = sh("touch arg; chmod 000 arg; python3 -c 'import sys; print(sys.argv[1])' arg");
    assert_eq!(out["status"], 0, "{out}");
    assert_eq!(out["stdout_b64"], B64.encode("arg\n"));
    let denied = sh(
        "echo secret >arg; chmod 000 arg; python3 -c 'import sys; print(open(sys.argv[1]).read())' arg",
    );
    assert_ne!(denied["status"], 0);
    assert_eq!(denied["stdout_b64"], "");
    let err = decode(denied["stderr_b64"].as_str().unwrap()).unwrap();
    assert!(
        String::from_utf8_lossy(&err).contains("PermissionError"),
        "{denied}"
    );
}

#[test]
fn prefetch_preserves_filter_error_status_and_input_cursor() {
    for input in [
        "no_dir/a",
        "deny",
        "no_dir/../start",
        "sealed/x",
        "sealed/../start",
    ] {
        let out = sh(&format!(
            "mkdir sealed; touch deny; chmod 000 deny sealed; printf kept | sh -c 'grep x {input}; echo $?; cat'"
        ));
        assert_eq!(out["stdout_b64"], B64.encode("2\nkept"), "{input}: {out}");
        assert_ne!(out["stderr_b64"], "");
    }
}

#[test]
fn missing_script_parents_reach_the_interpreter_without_staging_an_alias() {
    for src in [
        "python3 __pycache__/late.wagent-1.pyc",
        "python3 -B absent/deep/source.py",
        "echo 'print(99)' >alias; python3 absent/../alias alias",
        "echo 'print(98)' >alias; python3 alias/../alias alias",
    ] {
        let out = sh(src);
        assert_eq!(out["status"], 2, "{src}");
        assert_eq!(out["stdout_b64"], "");
        let stderr = decode(out["stderr_b64"].as_str().unwrap()).unwrap();
        assert!(stderr.starts_with(b"python3: can't open file"), "{src}");
        assert_eq!(out["mkdirs"], json!({}));
    }
    let denied = sh(
        "mkdir private; echo 'print(97)' >private/a.py; chmod 000 private; python3 private/a.py",
    );
    assert_ne!(denied["status"], 0);
    assert_eq!(denied["stdout_b64"], "");
}
#[test]
fn python_cache_tracks_stdin_sources_and_existing_permissions() {
    let result = sh(
        "mkdir sub && echo 'print(39)' >sub/m.py && printf 'sub/m.py\\n' | python3 -m py_compile - && echo 'print(74)' >sub/m.py && python3 -m py_compile sub/m.py && rm sub/m.py && python3 sub/__pycache__/m.wagent-1.pyc",
    );
    assert_eq!(result["status"], 0, "{result}");
    assert_eq!(result["stdout_b64"], B64.encode("74\n"));
    let result = sh(
        "echo 'print(123)' > m.py && mkdir __pycache__ && chmod 0500 __pycache__ && python3 -m py_compile m.py",
    );
    assert_ne!(result["status"], 0, "{result}");
    assert!(result["writes"]["/w/__pycache__/m.wagent-1.pyc"].is_null());
}

#[test]
fn long_listing_uses_committed_lengths_directory_blocks_and_mode_bits() {
    let result =
        sh("mkdir test; printf x > test/small; chmod 0750 test/small; mkdir test/sub; ls -l test");
    assert_eq!(result["status"], 0, "{result}");
    assert_eq!(
        result["stdout_b64"],
        B64.encode(concat!(
            "total 5\n",
            "-rwxr-x---    1 agent    agent            1 Jan  1  1970 small\n",
            "drwxr-xr-x    1 agent    agent         4096 Jan  1  1970 sub\n",
        ))
    );
    let result = sh("mkdir x; touch x/.dot; touch x/b; touch x/a; ls -A x; ls -d x; ls -l x/.dot");
    assert_eq!(
        result["stdout_b64"],
        B64.encode(
            ".dot\na\nb\nx\n-rw-r--r--    1 agent    agent            0 Jan  1  1970 x/.dot\n"
        )
    );
}
#[test]
fn tree_format_order_and_errors() {
    let r = sh(
        "mkdir -p d/cc/inner; touch d/cc/demo d/AA d/.hidden d/!z d/b; chmod 751 d/b; LANG=en_US.UTF-8 tree -F d",
    );
    assert_eq!(r["status"], 0, "{r}");
    assert_eq!(r["stdout_b64"], B64.encode(
        "d/\n├── AA\n├── b*\n├── cc/\n│\u{a0}\u{a0} ├── demo\n│\u{a0}\u{a0} └── inner/\n└── !z\n\n3 directories, 4 files\n"
    ));
    let r = sh("mkdir -p d/sub; touch d/.h d/sub/f; LC_ALL=C.UTF-8 tree -LaF d");
    assert_ne!(r["status"], 0);
    let r = sh("mkdir -p d/sub; touch d/.h d/sub/f; LC_ALL=C.UTF-8 tree -aF -L 1 --noreport d");
    assert_eq!(r["stdout_b64"], B64.encode("d/\n├── .h\n└── sub/\n"));
    let r = sh("mkdir empty; tree empty missing");
    assert_eq!(r["status"], 2);
    assert_eq!(
        r["stdout_b64"],
        B64.encode("empty\nmissing  [error opening dir]\n\n0 directories, 0 files\n")
    );
}
#[test]
fn shell_writes_and_reads() {
    let r = sh("printf '%s\\n' \"$V\" > 'my file'; cat 'my file' | cat");
    assert_eq!(r["status"], 0);
    assert_eq!(r["stdout_b64"], B64.encode("two words\n"));
    assert_eq!(r["writes"]["/w/my file"]["mode"], 420);
}
#[test]
fn arithmetic_parameters_have_no_secondary_shell_evaluation() {
    let r = sh(
        r#"set -- 17 -2; x=3; echo "$(($1 * x + $2)):$((1 || 3/0))"; echo '$((2 + 1))'; echo "$((1<<3 | 2))""#,
    );
    assert_eq!(r["stdout_b64"], B64.encode("49:1\n$((2 + 1))\n10\n"), "{r}");
    for expr in [
        "1/0",
        "08",
        "10#",
        "1 +",
        "x++",
        "1 = 4",
        "x",
        "$(touch leak)",
        "1.0",
        "000+0x",
        "1/",
    ] {
        let r = sh(&format!(
            "x='$(touch leak)'; echo $(({expr})); echo reached"
        ));
        assert_ne!(r["status"], 0, "{expr} {r}");
        assert_eq!(r["writes"], json!({}));
    }
    assert_ne!(sh("set -u; echo $((absent+1))")["status"], 0);
    assert_ne!(sh(&format!("echo $(({}0))", "!".repeat(100)))["status"], 0);
}

#[test]
fn stat_and_multicall_commands_respect_workspace_permissions() {
    let r = sh(r#"mkdir sub; printf 'two [a]\n' > sub/input; chmod 711 sub
PATH=/nowhere; /bin/busybox grep -Fq '[a]' sub/input && /bin/busybox stat -c '%a %n' sub sub/input
/bin/chmod 000 sub/input
/bin/stat --format='%a %% %s' -- sub/input
/bin/chmod 600 sub; /bin/stat -c %a sub/input"#);
    assert_eq!(
        r["stdout_b64"],
        B64.encode("711 sub\n644 sub/input\n0 % 8\n"),
        "{r}"
    );
    assert_eq!(r["status"], 1);
    assert_eq!(sh("busybox nosuch")["status"], 127);
    assert_eq!(sh("busybox ./start")["status"], 127);
    assert_eq!(sh("echo hello | busybox grep -Fq absent")["status"], 1);
    assert_eq!(sh("stat -c %a start/")["status"], 1);
    let part = sh("stat -c%s missing start");
    assert_eq!(part["status"], 1);
    assert_eq!(
        part["stdout_b64"],
        B64.encode(format!("{}\n", "#!/bin/bash\necho \"$V\"".len()))
    );
}

#[test]
fn path_and_explicit_invocation_agree() {
    assert_eq!(sh("PATH=/empty; cat start")["status"], 127);
    let r = sh(
        "PATH=/bin; command -v file || /native/bin/file start; PATH=/native/bin:/bin; which file",
    );
    assert_eq!(
        r["stdout_b64"],
        B64.encode("start: Bourne-Again shell script, ASCII text executable\n/native/bin/file\n")
    );
    assert_eq!(r["status"], 0);
}
#[test]
fn command_location_is_shared_by_lookup_and_execution() {
    let r = sh(
        "PATH=/bin; command -v cd echo cat; which cd echo cat; echo $?; /bin/echo ok; /bin/cd .",
    );
    assert_eq!(
        r["stdout_b64"],
        B64.encode("cd\necho\n/bin/cat\n/bin/echo\n/bin/cat\n1\nok\n")
    );
    assert_eq!(r["status"], 127);
    assert_eq!(
        sh("PATH=.; command -v echo; echo yes")["stdout_b64"],
        B64.encode("echo\nyes\n")
    );
    assert_eq!(sh("PATH=.; /usr/bin/which echo")["status"], 1);
    assert_eq!(sh("PATH=.; which echo")["status"], 127);
}
#[test]
fn path_search_distinguishes_hidden_missing_and_nonexecutable_commands() {
    let result = sh(
        "PATH=.:/bin; command -v start; which start; echo $?; start; echo $?; command -v ./start; echo $?; other; echo $?",
    );
    assert_eq!(
        result["stdout_b64"],
        B64.encode("./start\n1\n126\n1\n127\n")
    );
    let result = sh(
        "mkdir d; cp start d/start; chmod +x d/start; PATH=.:d:/bin; command -v start unknown; echo $?; which start; start",
    );
    assert_eq!(
        result["stdout_b64"],
        B64.encode("d/start\n0\nd/start\ntwo words\n")
    );
    assert_eq!(sh("mkdir d; PATH=.; d")["status"], 127);
    assert_eq!(sh("mkdir d; ./d")["status"], 126);
    assert_eq!(sh("mkdir d; chmod 000 d; d/start")["status"], 126);
    assert_eq!(sh("missing/start")["status"], 127);
    assert_eq!(
        sh("mkdir d; chmod 000 d; PATH=d:/bin; cat start")["status"],
        0
    );
    assert_eq!(
        sh("printf '\\177ELF' >f; chmod 700 f; PATH=.; f")["status"],
        126
    );
}
#[test]
fn executable_permission() {
    let r = sh("./start; echo $?; chmod +x start && ./start");
    assert_eq!(r["stdout_b64"], B64.encode("126\ntwo words\n"));
    assert_eq!(r["writes"]["/w/start"]["mode"], 493);
}
#[test]
fn errors() {
    assert_eq!(sh("cat missing")["status"], 1);
    let q = br#"{"v":1,"argv":["not_a_command"],"cwd":"/"}"#;
    assert!(invoke(q).is_none());
    assert_eq!(
        serde_json::from_slice::<Value>(&dispatch(q)).unwrap()["status"],
        127
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&dispatch(b"{}")).unwrap()["status"],
        2
    );
}
#[test]
fn heredoc_quoting_and_pipeline() {
    let r =
        sh("cat <<'DONE' | cat > tmp\n$V\nDONE\ncat tmp; cat <<-END\n\t'$V' $(echo yes)\n\tEND\n");
    assert_eq!(r["status"], 0);
    assert_eq!(r["stdout_b64"], B64.encode("$V\n'two words' yes\n"));
    assert_ne!(sh("cat <<Q\nno terminator")["status"], 0);
}
#[test]
fn script_control() {
    let r = sh(
        "mkdir -p child; if [ -d child ]; then echo yes; else exit 9; fi; echo $(printf ok) >> child/seen",
    );
    assert_eq!(r["stdout_b64"], B64.encode("yes\n"));
    assert_eq!(r["writes"]["/w/child/seen"]["data_b64"], B64.encode("ok\n"));
}
