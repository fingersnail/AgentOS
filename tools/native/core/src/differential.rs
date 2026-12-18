//! Differential checks only. No host process API is linked into the guest.
extern crate std;
use super::*;
use std::{fs, os::unix::fs::PermissionsExt, process::Command};

pub(super) fn check_inflate(input: &[u8], status: i32, data: &[u8]) {
    use std::{io::Write, process::Stdio};
    let mut child = Command::new("gzip")
        .arg("-dc")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let reference = std::thread::scope(|scope| {
        scope.spawn(move || stdin.write_all(input).unwrap());
        child.wait_with_output().unwrap()
    });
    assert_eq!(Some(status), reference.status.code());
    assert_eq!(data, reference.stdout);
}

#[test]
fn bash_bytes_exit_mode_and_cwd() {
    let dir = std::env::temp_dir().join(format!(
        "native-command-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&dir).unwrap();
    for (i, src) in [
        r#"mkdir d; echo 'echo "$0 $1"' >probe; cp probe d/probe; chmod 750 d/probe; PATH=.:d:/bin; command -v probe absent; which probe; probe "two words" >dest; cat dest"#,
        r#"echo 'echo hello' >probe; PATH=.:/bin; command -v probe; which probe; echo $? >dest; command -v ./probe; echo $? >>dest; cat dest"#,
        "echo 'iVBORw0KGgoAAAANSUhEUgAAAAQAAAAFCAYAAABirU3bAAAADElEQVR4nGNgoAEAAABVAAHMDny0AAAAAElFTkSuQmCC' | base64 -d >blob; file blob >dest; cat dest",
        r#"printf '#!/bin/bash\necho ok\n' >example.sh; file example.sh; head -50 example.sh >dest; name=dest; cat "$name""#,
        "mkdir -p one/sub/../../two/ && test -d one/sub && test -d two/ && echo done >dest; test ! -e dest/ && test ! -e missing/../dest && cat ./one/../dest",
        "echo first >dest; test ! -e dest/. && test ! -e dest/../dest && test ! -e absent/dir && echo second >>dest; cat dest",
        r#"n=7; set -- 23 -3; printf '%d\n' "$(($1 + $2 * n))" "$((0x10 + 031))" "$((2 * (9 - n)))" >dest; cat dest"#,
        r#"x=2; while [ "$x" -lt 18 ]; do x=$((x * 2 + 1)); echo "$x"; done >dest; cat dest"#,
        r#"echo "$((1 || 4/0)) $((7 % 3 + 2 << 1)) $((~2 & 7)) $((-3 < 0 && 4 != 1))" >dest; cat dest"#,
        r#"echo before >dest; echo >dest "$(cat dest)"; cat dest"#,
        r#"printf 'a\ndest\n' | sh -c 'echo >"$(read b; echo "$b")" "$(read a; echo "$a")"; cat dest'"#,
        r#"echo 'printf "%s\n" "$(($1-9))"' >worker; sh worker 44 >dest; cat dest"#,
        r#"mkdir d; printf 'ab\000cd' >d/x; chmod 0510 d/x; stat -c '%n %a %s %%' d/x >dest; stat -c %a d d/x; cat dest"#,
        r#"umask 027; printf 'ab\000cd\n' | gzip -c >part.gz; cat part.gz part.gz | gzip -d >dest; wc -c dest; cat dest"#,
        r#"printf 'xy\377' | gzip -c >in.gz; echo seed >dest; chmod 600 dest; gunzip -c in.gz >dest; cat dest"#,
        r#"printf 'hello\n' | gzip -c >in.gz; zcat in.gz >dest; wc -l dest; test -f in.gz"#,
        r#"mkdir -p d2/k d1/k d3/no; touch d1/k/b d2/k/a d2/k/.hidden; printf '%s\n' d?/k/* d*/k/a d?/no/ d*/none d*/k/.h* >dest; cat dest"#,
        r#"mkdir -p 'x*'/one x2/two; touch 'x*'/one/a x2/two/a; printf '%s\n' x"*"/?*/a ./x*/*/a missing/*/b >dest; cat dest"#,
        r#"mkdir -p a/b a/c; touch a/b/name a/i; printf '%s\n' a/*/../i a/*/name a/*/ a/*/*/ >dest; cat dest"#,
        r#"mkdir -p 'root 1/dir' 'root 2/dir'; touch 'root 1/dir/f 1' 'root 2/dir/f 2'; p='root '; printf '[%s]\n' "$p"?/*/f* >dest; cat dest"#,
        r#"printf 'first\nsecond\n' | bash -c 'x=$(read line; echo "$line"); echo "$x"; cat' >dest; cat dest"#,
        r#"printf 'alpha\n' | echo "[$(cat)]" >dest; cat dest"#,
        r#"printf 'one\ntwo\n' | bash -c 'echo "$(cat <<<local)"; cat' >dest; cat dest"#,
        r#"echo 'x=$(cat); echo "$x"' >reader; printf 'rows\n' | . ./reader >dest; cat dest"#,
        r#"printf 'alpha beta\n' | for x in $(cat); do echo "$x"; done >dest; cat dest"#,
        r#"printf 'dest\n' | echo 'redirected' >"$(cat)"; cat dest"#,
        r#"printf 'abc\ndef\n' | bash -c 'echo "$(cat)" <<< ignored; cat' >dest; cat dest"#,
        r#"printf 'first\nsecond\n' | bash -c 'x=$(read a; echo "$a") y=$(cat); echo "$x:$y"' >dest; cat dest"#,
        r#"printf 'one\ntwo\n' | bash -c 'x=$(read line; echo "$line"; exit 9); echo "$?:$x"; read more; echo "$more"' >dest; cat dest"#,
        r#"IFS=:; x=':a::b:'; printf '<%s>\n' $x "$x" >dest; cat dest"#,
        r#"IFS=' :'; x=' :a :  : b  :    '; set -- $x; echo "$#" >dest; printf '<%s>\n' "$@" >>dest; cat dest"#,
        r#"IFS=' :'; x='a '; y=':b'; printf '<%s>\n' $x$y >dest; x='a:'; printf '<%s>\n' $x$y >>dest; cat dest"#,
        r#"IFS=; set -- "x y" "" "a:b"; printf '<%s>\n' $V "$*" $* "$@" >dest; cat dest"#,
        r#"IFS=:; set -- abc '' 'def:x'; printf '<%s>\n' "$*" $* "$@" $@ >dest; cat dest"#,
        r#"IFS=:; x='alpha:beta'; printf '<%s>\n' a:$x:b "$(echo a:b)" $(echo a:b) >dest; cat dest"#,
        r#"IFS=:; x='a:b'; unset IFS; printf '<%s>\n' $x $V >dest; cat dest"#,
        r#"mkdir 'a b'; dir='a b'; touch "$dir/one.txt" "$dir/two.txt"; printf '%s\n' "$dir"/*.txt "$dir"/"*.txt" >dest; cat dest"#,
        r#"touch 'w*aa' 'w?zz' wbaa; p='*'; printf '%s\n' w"$p"* w\?* w\** w"$p"aa >dest; cat dest"#,
        r#"mkdir s; touch s/a s/b s/.hide; printf '%s\n' 's/'? "s"/* 's/*' >dest; cat dest"#,
        r#"echo start >dest; x=`printf 'a b\n\n'; exit 7`; echo "$?:$x"; printf '<%s>\n' $x >>dest; cat dest"#,
        r#"x=outer; echo "`x=inner; echo "$x"`:$x" >dest; echo '`unexpanded`'; cat dest"#,
        r#"echo $(echo `printf ')a b('`) >dest; printf '<%s>\n' "`echo \`echo nested\``"; cat dest"#,
        r#"echo "a`printf '%s' 'b c'`d" >dest; echo \`escaped\`; cat dest"#,
        r#"export IFS=:; x='a:b c'; export x; bash -c 'printf "<%s>\n" $x' >dest; printf '<%s>\n' $x; cat dest"#,
        r#"IFS=:; echo 'v=a:b; printf "<%s>\n" $v' >script; source ./script >dest; bash ./script; cat dest"#,
        r#"IFS=:; x='a:b'; echo "$(printf '<%s>' $x)" >dest; cat dest"#,
        r#"echo "$(echo "$(printf '%s' 'one)two')")" >dest; cat dest"#,
        r#"private=secret; bash -c 'echo "<$private>"' >dest; echo "$private"; cat dest"#,
        r#"a=one b=$a; echo "$a/$b" >dest; export a; bash -c 'echo "$a/$b"'; cat dest"#,
        r#"export x; x=ok; bash -c 'echo "$x"' >dest; unset x; x=local; bash -c 'echo "<$x>"'; cat dest"#,
        r#"x=private; x=arg y="$x" bash -c 'echo "$x/$y"' >dest; echo "$x/$y"; cat dest"#,
        r#"x=outer; x=inner echo "$x" >dest; x=other bash -c 'echo "$x"'; echo "$x"; cat dest"#,
        r#"x=one; export x; x=two; export -n x; bash -c 'echo "$x"' >dest; echo "$x"; cat dest"#,
        r#"echo 'echo "$a/$b"' >show; a=local; export b=public; . ./show >dest; bash show; cat dest"#,
        r#"read priv <<<local; export x; read x <<<shared; bash -c 'echo "$priv/$x"' >dest; echo "$priv"; cat dest"#,
        r#"for arg in one two; do bash -c 'echo "<$arg>"' >>dest; echo "$arg"; done; cat dest"#,
        r#"set -a; x=two; set +a; y=one; bash -c 'echo "$x/$y"' >dest; cat dest"#,
        r#"echo init >dest; bash -euc 'echo "$1"; false; echo bad' arg first >>dest; echo $?; cat dest"#,
        r#"echo init >dest; bash -eo pipefail -c 'false | cat; echo bad'; echo $?; cat dest"#,
        r#"echo init >dest; printf 'echo "$1"\nfalse\necho bad\n' | bash -es -- first >>dest; echo $?; cat dest"#,
        r#"echo init >dest; printf 'echo "$1"\nfalse\necho bad\n' >file; bash -e -- file first >>dest; echo $?; cat dest"#,
        r#"echo safe >dest; false && echo bad | while read x; do echo wrong >>dest; done || cat dest"#,
        r#"echo safe >dest; true || echo a | if read x; then echo wrong >>dest; fi; cat dest"#,
        r#"echo begin >dest; false && true | cat | for x in a b; do echo bad; done >dest || cat dest"#,
        r#"printf 'one\ntwo\n' >rows; while read x; do echo "item:$x"; done <rows >dest; cat dest"#,
        r#"for x in a b; do echo "$x"; done | while read v; do echo "$v/$v"; done | cat >dest; cat dest"#,
        r#"printf 'val\n' | if read x; then echo "ok$x"; else echo bad; fi >dest; echo "$x"; cat dest"#,
        r#"if true; then echo a; echo b >&2; fi 2>&1 | cat >dest; cat dest"#,
        r#"echo before >dest; if false; then exit 7; else for i in a b; do echo "$i"; done; fi >>dest; cat dest"#,
        r#"while read -r x; do printf '%s' "$x"; done <<< "quoted word" >dest; cat dest"#,
        "while read x; do echo \"$x\"; done <<EOF >dest\none\n$V\nEOF\ncat dest",
        r#"echo start >dest; set -o pipefail; for x in a; do exit 7; done | true; echo $?; cat dest"#,
        r#"echo start >dest; ! false | if true; then exit 4; fi; echo $?; cat dest"#,
        r#"echo start >dest; if true; then echo changed; exit 8; fi >dest; echo bad"#,
        r#"echo start >dest; set -e; false && echo unused | while read x; do exit 2; done; cat dest"#,
        r#"read -r arg <<< " $V "; printf '<%s>\n' "$arg" >dest; cat dest"#,
        r#"read <<< '  escaped\ text  '; printf '%s' "$REPLY" >dest; cat dest"#,
        r#"set -- "two words" "" tail; printf '<%s>\n' "$#" "$@" >dest; shift; echo "$*"; cat dest"#,
        r#"printf '%s\n' $V "$V" a"$V" $unset "$unset" >dest; cat dest"#,
        r#"x=$(printf part; printf problem >&2; exit 9); echo "$?:$x" >dest; echo "$(false)ok"; cat dest"#,
        r#"mkdir a; V=keep; sh -c 'cd a; V=inside; printf "%s\n" "$0" "$#" "$@" > ../dest' cmd "x y" z; echo "$V"; cat dest"#,
        r#"echo 'printf "%s\n" "$@"' > args; sh args "$V" "" >dest; cat dest"#,
        r#"set -- orig; echo 'one=$1' > local; . ./local 'temp val'; printf "%s %s\n" "$one" "$1" >dest; cat dest"#,
        "printf 'from a file\\n\\n' > 'a b'; v=$(< 'a b'); rm -- 'a b' || exit 5; echo \"$v!\" >dest; cat dest",
        "printf '星\\t\\nα' > first; printf 'β\\n' > second; cat -nA first second >dest; cat dest",
        "printf 'red\\r\\nblue\\n' > seed; sed -i 's/\\r$//' seed; sed -i '1s|red|green|' seed; head -2 seed | tr a-z A-Z > dest; cat dest",
        "printf '%s\\n' \"$V\" > dest; chmod +x dest; cat dest; exit 19",
        "echo \"$V\"|cat >dest; printf 'diagnostic' >&2; cat dest",
        "mkdir sub && cd sub; cat <<'E' > ../dest\n$V\nE\ncat ../dest",
        "umask 027; for x in a b c; do printf '%s\\n' \"$x\" >> dest; done; test -s dest",
        "printf '#!/bin/sh\\necho ran\\n' > dest; chmod 700 dest && ./dest",
        "set -o pipefail; printf '%s' sample >dest; false | cat",
        "sh -c 'echo before >&2; echo after' >dest 2>&1; cat dest; echo separate >&2",
        r#"mkdir d; echo data >d/file; touch d/empty; chmod 750 d/file; find d -type d -o \( -size +0c -perm -700 \) -print0 >dest; cat dest"#,
        "mkdir d; touch d/f; find d -mindepth 1 -not -type d -print -print >dest; cat dest",
        "echo old >dest; chmod 200 dest; echo new >>dest; chmod 600 dest; cat dest",
        r#"printf '\0\101\377\xfe%s%b' "$V" '\0000\0101\xff\n' >dest; cat dest"#,
        r#"printf '%c:%i:%x:%o:%u\n' abc -010 0x1f 8 -1 >dest; cat dest"#,
        r#"echo -ne 'a\0b%v\033\cignored' >dest; printf -- '--%b\n' 'hi\c' unused >>dest; cat dest"#,
        r#"printf '%b' 'end\0' | cat >dest; printf '%c%s\n' X Y Z; cat dest"#,
        "cat <<'END' >dest\nnot executable\nEND\n./dest; echo $?",
        "echo 'first\nsecond' >dest\n\n# comment\n./missing",
        "echo failed >dest; false; true | echo \"$?\"; exit 21 | cat; echo continued",
        "for arg in one two; do echo \"$arg\" >>dest; exit 24; done; echo bad",
        "echo 'exit 23' >child; echo start >dest; . ./child; echo bad >>dest",
        "echo 'exit 9' >child; bash child; echo $? >dest; echo alive",
        "for x in one two; do for y in a b; do echo \"$x$y\" >>dest; exit 0; done; done; echo bad",
        "touch needle 2; chmod 000 needle 2; printf 'needle\\n' | grep -m 2 needle >dest; cat dest",
        "echo 's/cat/dog/g' >prog; echo cat | sed -fprog >dest; cat dest",
        "echo good > ./-file; grep -n -- good -file >dest; cat dest",
        "printf 'left' | cat >dest; cat dest - - <<<right | base64 | cat",
        "printf wrong | cat <<<real | tr a-z A-Z | cat >dest; cat dest; cat dest >&2",
        r#"printf 'one\ntwo\ntail' | sh -c 'read a; read b; echo "$a/$b"; cat; cat' >dest; cat dest"#,
        r#"printf 'a b c  d\nsecond\n' | bash -c 'read a b c; echo "$a/$b/$c"; read b <<<other; echo "$b"; cat' >dest; cat dest"#,
        r#"printf 'a\\ b \\ c  two\n' | bash -c 'read a b; printf "<%s><%s>" "$a" "$b"' >dest; cat dest"#,
        r#"printf 'a\\\nb\npartial' | bash -c 'read a; read b; echo "$?/$a/$b"' >dest; cat dest"#,
        r#"IFS=: read -r a b c <<<':a:b:c:'; echo "$a/$b/$c" >dest; IFS= read -r a <<< ' space '; echo "<$a>" >>dest; cat dest"#,
        r#"echo file >f; printf 'piped\n' | bash -c 'wc -l f; cat' >dest; cat dest"#,
        r#"v=outer; : >dest; printf 'one a b\ntwo 2\n' | while read -r v rest; do echo "$v/$rest" >>dest; done; cat dest; echo "$v" "#,
        r#"printf 'left\nright\n' | bash -c 'for n in a b; do read x; echo "$n=$x"; done' >dest; cat dest"#,
        r#"echo begin >dest; until test -f mark; do touch mark; echo once >>dest; done; while false; do exit 7; done; echo "$?"; cat dest"#,
        r#"echo begin >dest; for n in 1 2; do echo "$n" | while read v; do for x in a b; do echo "$x$v" >>dest; done; done; done; cat dest"#,
        r#"echo start >dest; set -o pipefail; false | while read x; do exit 6; done; echo "$?"; echo z | while read y; do exit 8; done; echo "$?"; echo alive >>dest"#,
        r#"echo begin >dest; while echo check; false; do echo bad; done; echo $?; until true; do false; done && cat dest"#,
        "printf 's\\000t' | command cat - - | base64 >dest; cat dest",
        "printf 'hi there\\nmore\\n' >rows; wc -l rows >dest; cat dest",
        "echo seed >dest; false && if true; then echo bad; else echo worse; fi || echo ok; echo $?",
        "echo seed >dest; true || if false; then true; fi; echo $?; if false; then false; elif true; then echo chosen; else exit 9; fi",
        "set -e; echo seed >dest; if false; then echo bad; elif false; then exit 3; fi && echo survived",
        "set -e; echo start >dest; if true; then false; echo kept >>dest; fi && cat dest",
        "echo seed >dest; if true; then false; elif echo bad; then echo wrong; else exit 3; fi || echo fallback",
        "echo seed >dest; if if false; then exit 1; fi; then echo nested; fi",
        "set -eo pipefail; echo seed >dest; ! true | cat; echo $?; ! false | cat; echo $?",
        "set -e; echo seed >dest; ! ! false; echo $?; ! true && echo wrong || cat dest",
        "set -e; echo start >dest; for n in a b; do false; echo $n >>dest; done && cat dest",
        "set -e; echo seed >dest; if for n in a; do false; done; then exit 9; else echo ok; fi",
        "echo seed >dest; false && for x in one; do echo wrong; done || cat dest",
        "echo seed >dest; if true; then echo inside; if false; then false; else echo nested; fi; fi && echo after",
        "set -e; echo seed >dest; ! if true; then false; echo q; fi; echo $?; ! for x in y; do false; echo k; done; echo $?",
        "echo seed >dest; false && ! if true; then echo bad; fi || echo ok; ! true && echo wrong || cat dest",
    ]
    .iter()
    .enumerate()
    {
        let host = dir.join(i.to_string());
        fs::create_dir(&host).unwrap();
        let value = format!("λ - value {i}");
        let reference = Command::new("/bin/bash")
            .current_dir(&host)
            .env_clear()
            .env("V", &value)
            .env("PATH", "/usr/bin:/bin")
            .args(["-c", &format!("umask 022; {src}")])
            .output()
            .unwrap();
        let req = serde_json::json!({"v":1,"argv":["/bin/bash","-c",src],"cwd":"/w","env":{"V":value}});
        let response: Response =
            serde_json::from_slice(&dispatch(&serde_json::to_vec(&req).unwrap())).unwrap();
        assert_eq!(Some(response.status), reference.status.code(), "case {i}");
        assert_eq!(
            decode(&response.stdout_b64).unwrap(),
            reference.stdout,
            "case {i}"
        );
        assert_eq!(
            decode(&response.stderr_b64).unwrap(),
            reference.stderr,
            "case {i}"
        );
        let file = &response.writes["/w/dest"];
        let actual = host.join("dest");
        assert_eq!(
            file.mode as u32,
            fs::metadata(&actual).unwrap().permissions().mode() & 0o7777,
            "case {i}"
        );
        assert_eq!(
            decode(&file.data_b64).unwrap(),
            fs::read(actual).unwrap(),
            "case {i}"
        );
    }
    fs::remove_dir_all(dir).unwrap();
}
