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

function* sql(n) {
  yield* check("python3 -c 'import sqlite3; c=sqlite3.connect(\":memory:\"); print(c.execute(\"select ? * ?\",("+n+",7)).fetchone()[0]); c.close()'", (n*7)+'\n');
}

function* transactions(n) {
  yield* check(`python3 -c 'import sqlite3
db=sqlite3.connect("rows.db")
db.execute("create table t(k integer primary key)")
with db:
    db.execute("insert into t values(?)",(${n},))
db.execute("insert into t values(?)",(${n+1},))
db.rollback()
db.close()'`, '');
  yield* check(`python -c 'import sqlite3
d=sqlite3.connect("rows.db")
a=d.execute("select k from t")
b=d.execute("select count(*) from t")
print(b.fetchone(),a.fetchmany(2),a.fetchone())
with d:
    d.execute("delete from t")
    raise ValueError("rollback")'`, new RegExp('^\\(1,\\) \\[\\(' + n + ',\\)\\] None\\nValueError'), 1);
  yield* check('python3 -c \'import sqlite3; print(sqlite3.connect("rows.db").execute("select k from t").fetchall())\'', '[('+n+',)]\n');
  return 'transactions-ok';
}

function* files(n) {
  yield* sql(n);
  yield* check("printf '%s\\n' 'import sys' 'open(\"answer\", \"w\").write(str(int(sys.argv[1])**2))' > square.py", '');
  yield* check('python3 square.py ' + n, '');
  yield* check("cat answer | python -c 'print(int(input())+3)'", (n*n+3)+'\n');
  yield* check("chmod 400 answer && python -c 'open(\"answer\", \"w\")'", /PermissionError/, 1);
  yield* check("cat answer", String(n*n));
  yield* check(`python3 -c 'import inspect
from collections import deque
def pop_all(n: int):
    q=deque([n,n+1])
    while q:
        yield q.popleft()
print(inspect.signature(pop_all))
print(sum(pop_all(${n})))'`, '(n: int)\n' + (n+n+1) + '\n');
  yield* check("printf 'n="+n+"\\nn+1\\n_*2\\n' | python3 -iq 2>prompts", (n+1)+'\n'+(n*2+2)+'\n');
  yield* check('cat prompts', '>>> >>> >>> >>> \n');
  yield* check(`python3 -c 'import heapq
class Job:
    def __init__(self, priority):
        self.priority=priority
    def __lt__(self, other):
        return self.priority<other.priority
q=[]
for i,x in enumerate([7,1,2]):
    heapq.heappush(q, Job(x+i))
print([heapq.heappop(q).priority for i in range(3)])'`, '[2, 4, 7]\n');
  return 'files-ok';
}

function* calls(n) {
  yield* sql(n);
  yield* check(`python3 -c 'import json
v=json.loads("[2.5,1e-3,{\\"s\\":3}]")
print(v==[2.5,0.001,{"s":3}])'`, 'True\n');
  yield* check(`python -c 'import struct; print(struct.unpack(">I", struct.pack(">I", ${n}))[0])'`, n+'\n');
  yield* check(`python3 -c 'import numpy as np; x,r,k,s=np.linalg.lstsq(np.array([[2.,4.],[1.,2.]]),np.ones(2),rcond=None); print(k,r.tolist())'`, '1 []\n');
  yield* check("python3 -c 'import numpy as np; print(np.array([1.0,"+n+".0]).sum())'", (1+n)+'.0\n');
  yield* check("python3 -c 'import asyncio\nasync def f():\n    await asyncio.sleep(0.01)\n    print(\"ready\")\nasyncio.run(f())'", 'ready\n');
  yield* check("python -c 'import re; print(re.search(\"[0-9]+\", \"v"+n+"\").group(0))'", n+'\n');
  yield* check("python -c 'import sys; sys.exit(17)'", '', 17);
  yield* check(`python3 -c 'import asyncio, signal
async def stop():
    await asyncio.sleep(0)
    signal.raise_signal(signal.SIGINT)
async def root():
    loop=asyncio.get_running_loop()
    loop.create_task(stop())
    try:
        await asyncio.Event().wait()
    finally:
        await asyncio.sleep(0)
        print("done")
try:
    asyncio.run(root())
except KeyboardInterrupt:
    print("caught")'`, 'done\ncaught\n');
  yield* check(`python3 -c 'import asyncio
async def child(i):
    try:
        await asyncio.sleep(60)
    finally:
        with open(f"released-{i}", "w") as out:
            out.write(str(i))
async def main():
    await asyncio.gather(child(2),child(3))
asyncio.run(main())' & p=$!; sleep 0.5; kill -INT "$p"; wait "$p"; echo "$?"`, 'KeyboardInterrupt\n130\n');
  yield* check('cat released-2 released-3', '23');
  yield* check(`python3 -c 'import asyncio, inspect
async def current():
    return asyncio.get_running_loop()
with asyncio.Runner() as r:
    loop=r.run(current())
    print(loop is r.run(current()))
print(loop.is_closed())
for f in [asyncio.Runner.run, asyncio.Runner._on_sigint]:
    print(f.__name__, f.__name__ in inspect.getsource(f))'`, 'True\nTrue\nrun True\n_on_sigint True\n');
  return 'calls-ok';
}

assert.equal(process.env.AGENT_OS_VM_RESERVED, '1');
assert(!process.env.AGENT_OS_TOOL_VOLUME);
const cases = [
  {title:'script and files', recipe:files(randomInt(3,1000)), expected:'files-ok'},
  {title:'transactions', recipe:transactions(randomInt(3,1000)), expected:'transactions-ok'},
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
      assert.deepEqual(tasks.map(t => t.outcomes.length), [10,3,12]);
      assert(tasks.every(t => t.outcomes.every(o => o.tool === 'native_run')));
    }
  })
}, {hostPort, cwd:process.cwd(), runner:resolve('tools/run-qemu.sh'), kernel:resolve(process.argv[2]),
    timeoutMs:120000, onEvidence:() => {}});
console.log('25 native worker commands passed');
