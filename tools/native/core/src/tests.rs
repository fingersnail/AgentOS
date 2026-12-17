use super::*;
use serde_json::{Value, json};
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
