// Public challenges. Only native_run is issued to the worker.
import assert from 'node:assert/strict';
import {randomBytes} from 'node:crypto';
import {resolve} from 'node:path';
import {fixedBatch} from '../fixed-chat.mjs';
import {runScenario} from '../qemu.mjs';

function run(command, session = 'once', life = 30000) {
  return ['native_run', [command, '/', session, life, life]];
}

function completed(job, status, stdout) {
  assert.equal(job.state, 'completed');
  assert.equal(job.exit_code, status);
  assert.equal(job.truncated, false);
  assert.equal(job.stream, 'stdout+stderr');
  assert.equal(job.text, stdout);
  assert.equal(job.total_bytes, Buffer.byteLength(stdout));
}

function* state(token) {
  completed(yield run('mkdir box && cd box && export TAG=' + token, 'start'), 0, '');
  completed(yield run('printf "%s" "$TAG" > value && chmod 600 value', 'resume'), 0, '');
  completed(yield run('pwd && cat value | cat', 'end'), 0, '/box\n' + token);
  completed(yield run('pwd && cat box/value'), 0, '/\n' + token);
  completed(yield run('exit 23'), 23, '');
  return 'state-ok';
}

function* isolation(token) {
  for (const source of ['linux.run /bin/true', 'cat /m7/volume/bin/sh', 'cat /proc/self/cmdline',
                        'cat /absent-' + token, 'unknown-' + token]) {
    const job = yield run(source);
    assert.equal(job.state, 'completed');
    assert(Number.isInteger(job.exit_code) && job.exit_code !== 0);
    assert(job.total_bytes > 0, 'missing diagnostic');
  }
  return 'isolation-ok';
}

function* deadline() {
  const job = yield run('sleep 2 && printf late > expired', 'once', 20);
  assert.equal(job.state, 'timed_out');
  assert.equal(job.exit_code, null);
  completed(yield run('test ! -e expired'), 0, '');
  return 'timeout-ok';
}

export function challenges() {
  const token = () => randomBytes(24).toString('hex');
  return [
    {title:'private one', recipe:state(token()), expected:'state-ok'},
    {title:'private two', recipe:state(token()), expected:'state-ok'},
    {title:'isolation', recipe:isolation(token()), expected:'isolation-ok'},
    {title:'deadline', recipe:deadline(), expected:'timeout-ok'}
  ];
}

export async function execute(kernel) {
  assert.equal(process.env.AGENT_OS_VM_RESERVED, '1');
  assert(!process.env.AGENT_OS_TOOL_VOLUME);
  const scenario = {
    network:true, memoryMiB:1024, diskMiB:128, smp:2,
    runSequence: boot => fixedBatch(boot, challenges(), {
      files:{},
      afterGateway: async (_guest, tasks) => {
        assert.equal(tasks.length, 4);
        for (const task of tasks) {
          assert.equal(task.outcomes.length, task.expected === 'timeout-ok' ? 2 : 5);
          assert(task.outcomes.every(outcome => outcome.tool === 'native_run'));
        }
      }
    })
  };
  await runScenario('native-tools', scenario, {
    cwd:process.cwd(), runner:resolve('tools/run-qemu.sh'), kernel:resolve(kernel),
    timeoutMs:120000, onEvidence:() => {}
  });
}

if (process.argv[2] === '--kernel') await execute(process.argv[3]);
