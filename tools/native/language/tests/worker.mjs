import {createServer} from 'node:net';
import {once} from 'node:events';
import assert from 'node:assert/strict';
import {randomInt} from 'node:crypto';
import {resolve} from 'node:path';
import {fixedBatch} from '../../../../tests/fixed-chat.mjs';
import {runScenario} from '../../../../tests/qemu.mjs';

function* check(cmd, text, exit = 0) {
  const job = yield ['native_run', [cmd, '/', 'once', 30000, 30000]];
  assert.equal(job.state, 'completed');
  assert.equal(job.truncated, false);
  assert.equal(job.stream, 'stdout+stderr');
  assert.equal(job.exit_code, exit, job.text);
  if (typeof text === 'string') assert.equal(job.text, text);
  else assert.match(job.text, text);
  assert.equal(job.total_bytes, Buffer.byteLength(job.text));
}

function* files(n) {
  yield* check("printf '%s\\n' 'import sys' 'open(\"answer\", \"w\").write(str(int(sys.argv[1])**2))' > square.py", '');
  yield* check('python3 square.py ' + n, '');
  yield* check("cat answer | python -c 'print(int(input())+3)'", (n*n+3)+'\n');
  yield* check("chmod 400 answer && python -c 'open(\"answer\", \"w\")'", /PermissionError/, 1);
  yield* check("cat answer", String(n*n));
  return 'files-ok';
}

function* calls(n) {
  yield* check("python3 -c 'import numpy as np; print(np.array([1.0,"+n+".0]).sum())'", (1+n)+'.0\n');
  yield* check("python3 -c 'import asyncio\nasync def f():\n    await asyncio.sleep(0.01)\n    print(\"ready\")\nasyncio.run(f())'", 'ready\n');
  yield* check("python -c 'import re; print(re.search(\"[0-9]+\", \"v"+n+"\").group(0))'", n+'\n');
  yield* check("python -c 'import sys; sys.exit(17)'", '', 17);
  return 'calls-ok';
}

assert.equal(process.env.AGENT_OS_VM_RESERVED, '1');
assert(!process.env.AGENT_OS_TOOL_VOLUME);
const cases = [
  {title:'script and files', recipe:files(randomInt(3,1000)), expected:'files-ok'},
  {title:'arrays and timer', recipe:calls(randomInt(3,1000)), expected:'calls-ok'},
];
// Pick an unprivileged loopback port under the VM lease so the runner
// uses direct forwarding and keeps every temporary path in private output.
const portProbe = createServer();
portProbe.listen(0, '127.0.0.1');
await once(portProbe, 'listening');
const hostPort = portProbe.address().port;
portProbe.close();
await once(portProbe, 'close');
await runScenario('native-tools', {
  network:true, accel:'kvm', memoryMiB:1024, diskMiB:128, smp:2,
  runSequence:boot => fixedBatch(boot, cases, {
    files:{},
    afterGateway:async (_guest, tasks) => {
      assert.deepEqual(tasks.map(t => t.outcomes.length), [5,4]);
      assert(tasks.every(t => t.outcomes.every(o => o.tool === 'native_run')));
    }
  })
}, {hostPort, cwd:process.cwd(), runner:resolve('tools/run-qemu.sh'), kernel:resolve(process.argv[2]),
    timeoutMs:120000, onEvidence:() => {}});
console.log('9 Python worker commands passed');
