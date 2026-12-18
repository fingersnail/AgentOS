// Public generated challenges against the real worker interface in a guest.
import assert from 'node:assert/strict';
import {resolve} from 'node:path';
import {fixedBatch} from '../../../../tests/fixed-chat.mjs';
import {runScenario} from '../../../../tests/qemu.mjs';
import {shellPage, shellPageBytes} from '../../../../tests/q1/shell-continuation.mjs';

const run = (cmd, mode = 'once', wait = 30000) => ['native_run',[cmd, '/', mode, wait, 30000]];
function completed(result, code, text) {
  assert.equal(result.state,'completed');
  assert.equal(result.exit_code,code,`expected ${code} and ${JSON.stringify(text)}. Received ${result.exit_code} and ${JSON.stringify(result.text)}`);
  assert.equal(result.text,text);
}

function* terminal() {
  const job = yield run('echo ready; sleep 8 && echo unexpected > stale', 'open:71', 10);
  assert.equal(job.state,'running');
  const polled = yield run('', 'poll:71', 150);
  assert.equal(polled.activity,job.activity);
  assert.equal(polled.state,'running');
  assert.equal(polled.offset,job.next_offset);
  assert.equal(job.text+polled.text,'ready\n');
  assert.equal(polled.version,1);
  const stop = yield run('\x03','interrupt:71', 20);
  assert.equal(stop.activity,job.activity);
  assert.equal(stop.state,'cancelled');
  assert.equal(stop.exit_code,130);
  assert.equal(stop.offset,polled.next_offset);
  assert.equal(stop.text,'');
  assert.equal(stop.version,2);
  completed(yield run('test ! -e stale'),0,'');
  return 'interrupted';
}
function* join() {
  const job = yield run('echo first >> log; echo head; sleep .04; echo second >> log; cat log', 'open:71', 0);
  assert.equal(job.state,'running');
  const done = yield run('', 'join:71', 50);
  assert.equal(done.activity,job.activity);
  completed(done,0,'head\nfirst\nsecond\n');
  assert.equal(done.version,2);
  completed(yield run('set -eo pipefail; false && if true; then echo wrong; fi || echo skipped; if ! sleep .01; then exit 8; elif sleep .01; then echo awake; else exit 9; fi && ! false | cat; echo $?'),0,'skipped\nawake\n0\n');
  return 'joined';
}
function* input() {
  completed(yield run('IFS=:; x=":one::two:"; printf "<%s>\\n" $x'),0,'<>\n<one>\n<>\n<two>\n');
  completed(yield run('d="two words"; mkdir "$d"; touch "$d/a" "$d/b"; printf "%s\\n" "$d"/*'),0,'two words/a\ntwo words/b\n');
  completed(yield run('v=`printf value; exit 7`; echo "$?:$v"'),0,'7:value\n');
  const open = yield run('printf "prompt> "; read -r a && echo "got $a"; cat; echo closed', 'open:71',150);
  assert.equal(open.state,'running');
  const first = yield run('a b','send:71',50);
  assert.equal(first.activity,open.activity);
  assert.equal(first.state,'running');
  assert.equal(open.text+first.text,'prompt> ');
  const second = yield run(' c\n一\nlast','send:71',150);
  assert.equal(second.activity,open.activity);
  assert.equal(second.offset,first.next_offset);
  assert.equal(second.state,'running');
  assert.equal(second.text,'got a b c\n一\n');
  const end = yield run('','eof:71');
  assert.equal(end.offset,second.next_offset);
  assert.equal(end.activity,open.activity);
  completed(end,0,'lastclosed\n');
  const wait = yield run('read text && echo "$text" > should-not-exist', 'open:72',10);
  assert.equal(wait.state,'running');
  const stop = yield run('\x03','interrupt:72');
  assert.equal(stop.state,'cancelled');
  assert.equal(stop.exit_code,130);
  completed(yield run('test ! -e should-not-exist'),0,'');
  const more = yield run('read a b; echo "$a|$b"; IFS=: read -r x y; echo "$x|$y"', 'open:73', 10);
  assert.equal(more.state,'running');
  const continued = yield run('joined\\\n', 'send:73', 50);
  assert.equal(continued.state,'running');
  assert.equal(continued.text,'');
  const fields = yield run('up  a b\nx:y:z\n', 'send:73');
  assert.equal(more.activity,fields.activity);
  completed(fields,0,'joinedup|a b\nx|y:z\n');
  const capture = yield run('printf "collect> "; v=$(cat); echo "got [$v]"', 'open:74',150);
  assert.equal(capture.state,'running');
  const sent = yield run('left\npart','send:74',150);
  assert.equal(sent.state,'running');
  assert.equal(sent.activity,capture.activity);
  assert.equal(capture.text+sent.text,'collect> ');
  const captured = yield run('','eof:74');
  assert.equal(captured.activity,capture.activity);
  assert.equal(captured.offset,sent.next_offset);
  completed(captured,0,'got [left\npart]\n');
  const pending = yield run('v=$(read x; echo "$x"); echo "$v" > never-created', 'open:75',10);
  assert.equal(pending.state,'running');
  const cancelled = yield run('\x03','interrupt:75');
  assert.equal(cancelled.state,'cancelled');
  assert.equal(cancelled.exit_code,130);
  completed(yield run('test ! -e never-created'),0,'');
  completed(yield run(`printf 'one\\ntwo\\n' | bash -c 'x=$(read a; echo "$a"); echo "[$x]"; cat'`),0,'[one]\ntwo\n');
  completed(yield run(`x=before; printf 'a b\\nc d\\n' | while read x y; do echo "$x/$y"; done; echo "$x"`),0,'a/b\nc/d\nbefore\n');
  completed(yield run(`printf 'one\\ntwo\\ntail' | bash -c 'read a; read b; echo "$a/$b"; cat; cat'`),0,'one/two\ntail');
  completed(yield run('false && echo skip | while read x; do echo bad >unexpected; done || echo skipped; test ! -e unexpected'),0,'skipped\n');
  completed(yield run(`printf 'one\\ntwo\\n' >rows; while read x; do echo "item/$x"; done <rows >log; cat log`),0,'item/one\nitem/two\n');
  completed(yield run('for x in a b; do echo "$x"; done | while read x; do echo "$x!" >&2; done 2>&1 | cat'),0,'a!\nb!\n');
  completed(yield run('echo value | if read x; then echo "$x"; sleep .01; echo done; fi >saved; cat saved'),0,'value\ndone\n');
  return 'stdin';
}
function* pages() {
  completed(yield run("cat <<'END' >plain\nhello\nEND\nsleep .01\n./plain"),126,'/bin/bash: line 6: ./plain: Permission denied\n');
  completed(yield run("echo 'exit 22' >stop; for x in a b; do echo $x; . ./stop; done; echo unreachable"),22,'a\n');
  completed(yield run("false; true | echo \"$?\"; exit 9 | cat; echo text"),0,'1\ntext\n');
  const payload = Buffer.from([0,255,65,66,0,27,90]);
  completed(yield run(String.raw`printf '\0\377AB' | cat >raw; printf '%b' '\0\eZ\cignored' >>raw; base64 <raw`),0,payload.toString('base64')+'\n');
  completed(yield run(': >>empty && wc -c <empty'),0,'0\n');
  completed(yield run('printf ab >>same & printf cd >>same; wait; wc -c <same'),0,'4\n');
  completed(yield run("echo old >log; chmod 200 log; echo new >>log; chmod 400 log; cat log"),0,'old\nnew\n');
  completed(yield run('echo prior >before; echo >before "$(cat before)"; cat before'),0,'prior\n');
  completed(yield run(`printf kept | sh -c 'python3 --version >/dev/null; cat'`),0,'kept');
  completed(yield run(`touch N=8; chmod 000 N=8; echo 'all:' >Makefile; make N=8 && echo built`),0,'built\n');
  const denied = yield run('touch forbidden >>log');
  assert.notEqual(denied.exit_code,0);
  completed(yield run('test ! -e forbidden'),0,'');
  completed(yield run('mkdir -p a/b/../../sibling/ && test -d a/b && test -d sibling && echo keep >item'),0,'');
  for (const cmd of ['rm item/', 'echo lost >missing/../item', 'chmod 000 a; echo lost >a/../item']) {
    const rejected = yield run(cmd);
    assert.notEqual(rejected.exit_code,0);
  }
  completed(yield run('test ! -e item/. && test ! -e absent/x && cat item'),0,'keep\n');
  completed(yield run("echo early >&2; v=$(echo notice >&2; echo capture); echo $v; sh -c 'echo err >&2; echo last'"),0,'early\nnotice\ncapture\nerr\nlast\n');
  const job = yield run('sleep .02; echo final', 'once', 0);
  const initial = shellPage(null,job,'open',true);
  const done = yield ['shell_output',[job.activity,0,true]];
  shellPage(initial,done,'output',true);
  completed(done,0,'final\n');
  // The foreground reply can be final while the byte stream is not.
  // Split UTF-8 at both the preview and the first continuation boundary.
  const pattern = 'a'.repeat(4095)+'é'+'b'.repeat(32766)+'结\n';
  const first = yield run(`python3 -c 'print("a"*4095+"é"+"b"*32766+"结")' && exit 7`);
  assert.equal(first.state,'completed');
  assert.equal(first.exit_code,7);
  assert.equal(first.next_offset,4096);
  assert.equal(first.total_bytes,Buffer.byteLength(pattern));
  const chunks = [shellPageBytes(first)];
  let previous = first;
  for (const more of [true,false]) {
    const page = yield ['shell_output',[first.activity,previous.next_offset,false]];
    previous = shellPage(previous,page,'output',true);
    assert.equal(page.truncated,more);
    chunks.push(shellPageBytes(page));
  }
  assert.deepEqual(Buffer.concat(chunks),Buffer.from(pattern));
  return 'resumed';
}
function* packages() {
  completed(yield run("echo 'echo ready' >probe; PATH=.:/bin; command -v probe; which probe; echo $?; probe"),126,'./probe\n1\n/bin/bash: line 2: ./probe: Permission denied\n');
  completed(yield run("mkdir alt; cp probe alt/probe; chmod 750 alt/probe; PATH=.:alt:/bin; command -v probe missing; which probe; probe"),0,'alt/probe\nalt/probe\nready\n');
  completed(yield run("printf '\\177ELF' >blocked; chmod 700 blocked; ./blocked"),126,'binary execution prohibited\n');
  completed(yield run("echo 'iVBORw0KGgoAAAANSUhEUgAAAAEAAAACCAIAAAAW4yFwAAAAC0lEQVR4nGNggAAAAAgAAbdYc5UAAAAASUVORK5CYII=' | base64 -d > picture; /native/bin/file picture"),0,'picture: PNG image data, 1 x 2, 8-bit/color RGB, non-interlaced\n');
  completed(yield run("printf '#!/bin/bash\\necho ok\\n' > demo.sh && /native/bin/file demo.sh && head -50 demo.sh"),0,'demo.sh: Bourne-Again shell script, ASCII text executable\n#!/bin/bash\necho ok\n');
  completed(yield run('name=demo.sh; cat "$name"'),0,'#!/bin/bash\necho ok\n');
  const absentFile = yield run("file demo.sh && echo skipped");
  assert.equal(absentFile.exit_code,127);
  assert.match(absentFile.text,/file: command not found\n$/);
  completed(yield run('PATH=/native/bin:/bin; command -v file; file demo.sh picture'),0,
    '/native/bin/file\ndemo.sh: Bourne-Again shell script, ASCII text executable\npicture: PNG image data, 1 x 2, 8-bit/color RGB, non-interlaced\n');
  const listing = yield run("chmod 750 demo.sh; chmod 640 picture; ls -la picture demo.sh");
  assert.equal(listing.exit_code,0);
  assert.match(listing.text,/^-rwxr-x--- .* demo\.sh\n-rw-r----- .* picture\n$/);
  const deniedImage = yield run("chmod 000 picture; /native/bin/file picture");
  assert.notEqual(deniedImage.exit_code,0);
  assert.match(deniedImage.text,/Permission denied/);
  // Exercise the full shell -> worker -> interpreter -> SQL stack.
  completed(yield run(`cat >group.py <<'PY'
import duckdb, pandas as pd
f=pd.DataFrame({'g':['z','m','z'],'v':[2,7,4]})
c=duckdb.connect()
c.register('samples',f)
q='WITH t AS (SELECT g,SUM(v) AS total FROM samples GROUP BY g), s AS (SELECT g,ROW_NUMBER() OVER(ORDER BY total DESC) AS pos FROM t) SELECT g FROM s WHERE pos=1'
print(c.execute(q).df()['g'][0])
PY
python3 group.py`),0,'m\n');
  completed(yield run(`echo 'printf "%s\\n" "$(($1 * 4 + 3))"' > number.sh
sh number.sh 13 > computed && /bin/busybox grep -Fq '55' computed &&
chmod 0510 computed && stat -c '%s %a' computed`),0,'3 510\n');
  completed(yield run(`touch private; chmod 000 private
printf 'first\\n.read private\\n' | sh -c 'read label; sqlite3 :memory: "select 31;"; cat'
echo 'select 11;' >inner; echo '.read inner' >outer
printf 'first\\n.read outer\\n' | sh -c 'read label; sqlite3 :memory:'`),0,'31\n.read private\n11\n');
  const root = yield run('ls -ld /');
  assert.equal(root.exit_code,0);
  assert.match(root.text,/^drwxr-xr-x\s/);
  completed(yield run("mkdir d; echo x >d/in; chmod 750 d/in; find d -type d -o -perm -700 -print"),0,'d/in\n');
  completed(yield run("mkdir -p batch1/sub batch2/sub; touch batch1/sub/a batch2/sub/b; chmod 000 batch2; printf '%s\\n' batch?/s*/* batch*/sub/b && chmod 700 batch2 && rm -r batch1 batch2"),0,'batch1/sub/a\nbatch*/sub/b\n');
  completed(yield run(`echo '@prefix k: <urn:stock:> . k:b k:color "blue" . k:a k:color "amber" .' >d/colors.ttl
cat > select.py <<'PY'
import rdflib
g = rdflib.Graph()
g.parse('d/colors.ttl',format='turtle')
print(len(g.query('SELECT ?x WHERE { ?x k:color ?color }')))
PY
cat > minimize.py <<'PY'
import cvxpy as cp
n = int(input())
x = cp.Variable(n)
cp.Problem(cp.Minimize(cp.sum_squares(x)), [cp.sum(x) == 9, x >= 0]).solve()
assert abs(x.value[0] - 4.5) < 1e-7
print(n)
PY
set -o pipefail; python3 select.py | python3 minimize.py`),0,'2\n');
  const blocked = yield run('chmod 000 d/colors.ttl && python3 select.py');
  assert.notEqual(blocked.exit_code,0);
  completed(yield run(`mkdir -p sample/a && echo hi >sample/a/msg.txt && touch sample/.hidden && python3 - <<'PY'
from pathlib import Path
import shutil
folder = 'sample'
for path in Path('sample').rglob('*.txt'):
    print(path.read_text().strip())
shutil.rmtree(folder)
PY
test "$?" = 0 && test ! -e sample && test -f d/in`),0,'hi\n');
  completed(yield ['file_write',['/tmp/created','first']],0,'');
  const created = yield run('ls -l /tmp/created && chmod 0700 /tmp/created');
  assert.equal(created.exit_code,0);
  assert.match(created.text,/^-rw-r--r--\s/);
  completed(yield ['file_write',['/tmp/created','short']],0,'');
  const replaced = yield run('ls -l /tmp/created && cat /tmp/created');
  assert.equal(replaced.exit_code,0);
  assert.match(replaced.text,/^-rwx------\s.*\nshort$/);
  completed(yield run(`python3 -c "print('p'*8192)" > /tmp/page && echo tail >> /tmp/page && wc -c < /tmp/page`),0,'8198\n');
  completed(yield run("test -d \"$TMPDIR\" && python3 -c \"open('/tmp/example','w').write('mine')\" && cat /tmp/example"),0,'mine');
  completed(yield run("printf 'one\\nTWO\\n' | grep -n TWO | tr A-Z a-z"),0,'2:two\n');
  completed(yield run("touch needle; chmod 000 needle; printf 'one\\nneedle\\n' > rows; grep -n needle rows && wc -c rows && wc -l rows"),0,'2:needle\n11 rows\n2 rows\n');
  completed(yield run("echo 's/needle/new/' > filter; sed -ffilter rows"),0,'one\nnew\n');
  completed(yield run("printf 'x=12\\nx+1\\n_*2\\n' | python3 -iq 2>prompts"),0,'13\n26\n');
  completed(yield run("printf 54 > seed; echo 'n=9' > extra.py; printf 'import extra\\nprint(x-extra.n)\\n' | python3 -Biuq -c 'x=int(open(\"seed\").read())' 2>prompts"),0,'45\n');
  completed(yield run("echo 'print(77)' > ./-V; python3 -- -V"),0,'77\n');
  const absent = yield run("python3 __pycache__/late.wagent-1.pyc");
  assert.equal(absent.exit_code, 2);
  assert.match(absent.text, /python3: can't open file .*late[.]wagent-1[.]pyc/);
  const missing = yield run("echo 'print(98)' >opaque; chmod 000 opaque; python3 renamed.py opaque");
  assert.equal(missing.exit_code,2);
  assert.match(missing.text,/python3: can't open file .*renamed[.]py/);
  const locked = yield run("python3 opaque");
  assert.equal(locked.exit_code,2);
  assert.match(locked.text,/PermissionError/);
  completed(yield run("python3 -c 'import sys; print(sys.argv[1])' opaque"),0,'opaque\n');
  completed(yield run("printf kept | sh -c 'python3 unknown.py opaque 2>/dev/null; echo $?; cat'"),0,'2\nkept');
  completed(yield run("mkdir inaccessible; chmod 000 inaccessible; grep x inaccessible/../rows 2>/dev/null; echo $?; grep x opaque 2>/dev/null; echo $?; chmod 700 inaccessible && rm -r inaccessible"),0,'2\n2\n');
  completed(yield run("printf 'alpha\\n-H\\n' >flags; fgrep -ne -H flags && grep alpha flags -q && wc -l flags"),0,'2:-H\n2 flags\n');
  completed(yield run("python3 -c \"print('r'*540000)\" | gzip -c >single.gz && cat single.gz single.gz >many.gz && gzip --decompress --stdout many.gz >expanded && wc -c expanded && grep -q r expanded"),0,'1080002 expanded\n');
  completed(yield run("echo 'print(31)' > src.py && printf 'src.py\\n' | python3 -m py_compile - && echo 'print(99)' > src.py && python3 -m py_compile src.py && rm src.py && python3 __pycache__/src.wagent-1.pyc"),0,'99\n');
  completed(yield run("umask 027; python3 -c \"print('u'*131071)\" > original && cp original copy && printf '\\000\\377' >> copy && gzip -c copy > data.gz && gunzip -c data.gz > unpacked && wc -c original && wc -c unpacked && tail -c 2 unpacked | base64"),0,'131072 original\n131074 unpacked\nAP8=\n');
  completed(yield run("find . -name unpacked -perm 0640 -print"),0,'./unpacked\n');
  completed(yield run("umask 027; gzip -c original >part.gz && for i in 1 2 3 4 5 6 7 8 9 10; do cat part.gz part.gz; done | gzip -d >large && wc -c large && find . -name large -perm 0640 -print && rm large part.gz"),0,'2621440 large\n./large\n');
  completed(yield run("echo 'Goal 6 = 6. Proof. reflexivity. Qed.' > t.v; coqc t.v && coqchk t.vo"),0,'');
  completed(yield run("echo seed > a; python3 -c \"print(open('a').read().strip())\""),0,'seed\n');
  completed(yield run("mkdir calc; echo 'value=8' > calc/__init__.py; echo 'from . import more' > calc/__main__.py; echo 'from . import value' > calc/more.py; echo 'print(value+5)' >>calc/more.py; python3 -m calc"),0,'13\n');
  const fail = yield run("python3 -c 'import this_module_is_absent'");
  assert.notEqual(fail.exit_code,0);
  assert.match(fail.text,/ModuleNotFoundError/);
  completed(yield run(`x=private; export y=visible; python3 -c 'import os; print(os.getenv("x","absent")); print(os.getenv("y"))'`),0,'absent\nvisible\n');
  completed(yield run(`x=secret; bash -c 'echo "<$x>"'; x=temp bash -c 'echo "$x"'; echo "$x"`),0,'<>\ntemp\nsecret\n');
  completed(yield run(`bash -euo pipefail -c 'echo "$1"; false | cat; echo bad' label word; echo "$?"`),0,'word\n1\n');
  return 'linked';
}
function* buildInputs() {
  completed(yield run("touch NONE 'q!' w unused; chmod 000 NONE 'q!' w unused; vim -Nu NONE -es -c 'q!' && nvim -u NONE -i NONE -n -Es -c 'q!'"),0,'');
  completed(yield run("echo orig >renamed; echo previous >audit; echo q! >'batch run'; nvim -Nu NONE -es -V1unused -V2audit renamed -c w -S 'batch run' && cat renamed audit"),0,'orig\nprevious\nsourcing batch run\n');
  completed(yield run("echo q! >'rc?'; touch rc1; chmod 000 rc1; vim -es -S 'rc?'"),0,'');
  for (const operation of ['vim -es locked -c q!', 'nvim -es -S locked', "vim -es -V2locked -S 'batch run'"]) {
    const denied = yield run("touch locked; chmod 000 locked; "+operation);
    assert.equal(denied.exit_code,1);
    assert.match(denied.text,/Permission denied/);
  }
  completed(yield run("echo 'Goal 9 = 9. Proof. reflexivity. Qed.' >new.v; coqc new.v && coqchk new.vo"),0,'');
  completed(yield run("echo saved >new.vo; chmod 400 new.vo; coqc new.v 2>/dev/null; echo $?; cat new.vo"),0,'1\nsaved\n');
  completed(yield run(`cat >Makefile <<'EOF'
app: unit.f90
\tgfortran -o $@ $<
EOF
cat >unit.f90 <<'EOF'
program app
integer n
read(*,*) n
print '(I0)',n*3
end program
EOF
touch N=5; chmod 000 N=5; make N=5 >/dev/null && echo 7 | ./app`),0,'21\n');
  return 'dependencies';
}
function* database() {
  completed(yield run(`sqlite3 demo.db 'create table t(x); insert into t values(19),(23);'`),0,'');
  completed(yield run(`echo 'select sum(x) from t;' > query.sql; echo '.read query.sql' > run.sql; sqlite3 -readonly demo.db '.read run.sql'`),0,'42\n');
  const denied = yield run(`sqlite3 -readonly demo.db 'delete from t;'`);
  assert.equal(denied.state,'completed');
  assert.notEqual(denied.exit_code,0);
  completed(yield run(`sqlite3 -readonly demo.db 'select count(*) from t;'`),0,'2\n');
  completed(yield run(`chmod 400 demo.db; python3 -B -c "import sqlite3; d=sqlite3.connect('demo.db'); print(d.execute('select max(x) from t').fetchone()[0])"`),0,'23\n');
  const locked = yield run(`chmod 000 demo.db && sqlite3 -readonly demo.db 'select x from t;'`);
  assert.notEqual(locked.exit_code,0);
  return 'pages';
}
function* children() {
  completed(yield run("for n in a b; do sleep .01; printf %s \"$n\"; done; sh -c 'sleep .01; echo tail' | cat"),0,'abtail\n');
  const timed = yield ['native_run',["sh -c 'sleep 8; touch late'","/","once",1000,100]];
  assert.equal(timed.state,'timed_out');
  assert.equal(timed.exit_code,null);
  completed(yield run("test ! -e late"),0,'');
  completed(yield run("sh -c 'sleep 8; touch unexpected' & p=$!; sleep .02; kill -TERM $p; wait $p; echo $?; test ! -e unexpected"),0,'143\n');
  completed(yield run(`PID=57 python3 -c 'import os; print(os.getpid()); os.kill(os.getpid(),0)'`),0,'1\n');
  const pid = yield run(`python3 -c 'import os; print(os.getpid())' & p=$!; wait "$p"; echo "$p"`);
  assert.equal(pid.exit_code,0);
  assert.match(pid.text,/^([1-9][0-9]*)\n\1\n$/);
  assert.notEqual(pid.text,'1\n1\n');
  const denied = yield run(`python3 -c 'import os; os.kill(os.getpid()+1,0)'`);
  assert.notEqual(denied.exit_code,0);
  assert.match(denied.text,/PermissionError/);
  completed(yield run(`python3 -c 'import os, signal
try:
    os.kill(os.getpid(),signal.SIGINT)
except KeyboardInterrupt:
    print("handled")'`),0,'handled\n');
  completed(yield run('sleep 8 & p=$!; kill -0 "$p" && kill -INT "$p"; wait "$p"; echo "$?"'),0,'130\n');
  completed(yield run('printf child > child.log & p=$!; wait "$p" && cat child.log'),0,'child');
  completed(yield run('sleep .01 & a=$!; sleep .06 && printf ok >done.flag & b=$!; wait "$b" && cat done.flag && wait "$a"'),0,'ok');
  completed(yield run('sleep .01 && printf left >left & sleep .03 && printf right >right & wait && cat left right'),0,'leftright');
  // Two resumptions must preserve the child cursor and its buffered output.
  completed(yield run('printf a && sleep .02 && printf b && sleep .02 && echo c & wait "$!"'),0,'abc\n');
  completed(yield run('sleep 8 && touch forbidden & p=$!; sleep .04; kill -TERM "$p"; wait "$p"; echo $?; test ! -e forbidden'),0,'143\n');
  const children = Array(16).fill('sleep .05 && printf x >>fan &').join(' ');
  completed(yield run(children+' wait; wc -c <fan'),0,'16\n');
  completed(yield run('sleep .2 && touch after_close & sleep .02'),0,'');
  completed(yield run('sleep .24; test ! -e after_close'),0,'');
  const pending = yield run('sleep 8 && touch leaked & wait "$!"','open:107', 30);
  assert.equal(pending.state,'running');
  const stopped = yield run('\x03','interrupt:107');
  assert.equal(stopped.state,'cancelled');
  assert.equal(stopped.exit_code,130);
  completed(yield run('test ! -e leaked'),0,'');
  const siblings = yield run('echo started; sleep 9 && touch late1 & sleep 9 && touch late2 & sleep 9; echo resumed','open:108', 100);
  assert.equal(siblings.state,'running');
  const cancelled = yield run('\x03','interrupt:108');
  assert.equal(cancelled.activity,siblings.activity);
  assert.equal(cancelled.state,'cancelled');
  assert.equal(cancelled.exit_code,130);
  assert.equal(siblings.text+cancelled.text,'started\n');
  completed(yield run('test ! -e late1 && test ! -e late2'),0,'');
  completed(yield run('mkdir subdir; cd subdir && printf hello | tr a-z A-Z >log & p=$!; wait "$p" && cat subdir/log'),0,'HELLO');
  completed(yield run('false && touch skipped || printf fallback & p=$!; wait "$p" && test ! -e skipped'),0,'fallback');
  completed(yield run('true && sleep .08 && echo ended & p=$!; kill -INT "$p"; wait "$p"'),0,'ended\n');
  completed(yield run('true && sleep 8 && touch abandoned & p=$!; kill -TERM "$p"; wait "$p"; echo $?; test ! -e abandoned'),0,'143\n');
  completed(yield run('sleep 8 & p=$!; ps -ef | grep -c sleep; kill "$p"; wait "$p"'),143,'1\n');
  const missing = yield run('kill -INT 2');
  assert.equal(missing.exit_code,1);
  completed(yield run(`python3 - <<'PY'
import asyncio
async def once():
    await asyncio.sleep(0.02)
    print("awake")
asyncio.run(once())
PY`),0,'awake\n');
  return 'children';
}
const tasks = [
  {title:'interrupt',recipe:terminal(),expected:'interrupted'},
  {title:'join',recipe:join(),expected:'joined'},
  {title:'pages',recipe:pages(),expected:'resumed'},
  {title:'packages',recipe:packages(),expected:'linked'},
  {title:'build inputs',recipe:buildInputs(),expected:'dependencies'},
  {title:'children',recipe:children(),expected:'children'},
  {title:'input',recipe:input(),expected:'stdin'},
  {title:'database',recipe:database(),expected:'pages'},
  {title:'independent database',recipe:database(),expected:'pages'},
];
assert.equal(process.env.AGENT_OS_VM_RESERVED,'1');
assert(!process.env.AGENT_OS_TOOL_VOLUME);
assert(!process.env.AGENT_OS_LINUX_TOOLS);
await runScenario('native-tools', {
  network:true,memoryMiB:1024,diskMiB:128,smp:2,
  runSequence:boot=>fixedBatch(boot,tasks,{files:{},afterGateway:(_guest,rows)=>{
    assert.deepEqual(rows.map(r=>r.outcomes.length),[4,3,23,50,9,30,26,6,6]);
  }})
}, {cwd:process.cwd(),runner:resolve('tools/run-qemu.sh'),kernel:resolve(process.argv[2]),
    timeoutMs:120000,onEvidence:()=>{}});
console.log('native workers passed interruption, join, resume, packages, children, terminal input and SQL paging');
