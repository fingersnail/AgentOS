// Public generated challenges against the real worker interface in a guest.
import assert from 'node:assert/strict';
import {resolve} from 'node:path';
import {fixedBatch} from '../../../../tests/fixed-chat.mjs';
import {runScenario} from '../../../../tests/qemu.mjs';
import {shellPage} from '../../../../tests/q1/shell-continuation.mjs';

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
  return 'joined';
}
function* pages() {
  const job = yield run('sleep .02; echo final', 'once', 0);
  const initial = shellPage(null,job,'open',true);
  const done = yield ['shell_output',[job.activity,0,true]];
  shellPage(initial,done,'output',true);
  completed(done,0,'final\n');
  return 'resumed';
}
function* packages() {
  completed(yield run("test -d \"$TMPDIR\" && python3 -c \"open('/tmp/example','w').write('mine')\" && cat /tmp/example"),0,'mine');
  completed(yield run("printf 'one\\nTWO\\n' | grep -n TWO | tr A-Z a-z"),0,'2:two\n');
  completed(yield run("echo 'Goal 6 = 6. Proof. reflexivity. Qed.' > t.v; coqc t.v && coqchk t.vo"),0,'');
  completed(yield run("echo seed > a; python3 -c \"print(open('a').read().strip())\""),0,'seed\n');
  const fail = yield run("python3 -c 'import this_module_is_absent'");
  assert.notEqual(fail.exit_code,0);
  assert.match(fail.text,/ModuleNotFoundError/);
  return 'linked';
}
function* children() {
  completed(yield run('sleep 8 & p=$!; kill -0 "$p" && kill -INT "$p"; wait "$p"; echo "$?"'),0,'130\n');
  completed(yield run('printf child > child.log & p=$!; wait "$p" && cat child.log'),0,'child');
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
  {title:'children',recipe:children(),expected:'children'},
];
assert.equal(process.env.AGENT_OS_VM_RESERVED,'1');
assert(!process.env.AGENT_OS_TOOL_VOLUME);
assert(!process.env.AGENT_OS_LINUX_TOOLS);
await runScenario('native-tools', {
  network:true,memoryMiB:1024,diskMiB:128,smp:2,
  runSequence:boot=>fixedBatch(boot,tasks,{files:{},afterGateway:(_guest,rows)=>{
    assert.deepEqual(rows.map(r=>r.outcomes.length),[4,2,2,5,5]);
  }})
}, {cwd:process.cwd(),runner:resolve('tools/run-qemu.sh'),kernel:resolve(process.argv[2]),
    timeoutMs:120000,onEvidence:()=>{}});
console.log('native terminal: interrupt, join, resume and packages passed');
