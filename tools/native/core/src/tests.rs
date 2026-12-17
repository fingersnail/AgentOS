use super::*;
use serde_json::{Value, json};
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
fn scheduler_parks_before_side_effects_and_resumes_once() {
    let mut fs = Memory::default();
    fs.load(&mut Request {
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
fn sleep_releases_each_output_chunk_once() {
    let mut fs = Memory::default();
    fs.load(&mut Request {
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
fn shell_writes_and_reads() {
    let r = sh("printf '%s\\n' \"$V\" > 'my file'; cat 'my file' | cat");
    assert_eq!(r["status"], 0);
    assert_eq!(r["stdout_b64"], B64.encode("two words\n"));
    assert_eq!(r["writes"]["/w/my file"]["mode"], 420);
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
