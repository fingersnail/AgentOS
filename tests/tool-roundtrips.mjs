import assert from 'node:assert/strict';
import { workerToolbox } from './host/agents/worker-toolbox.mjs';
import { fixedBatch } from './fixed-chat.mjs';

export const paths = ['tests/host/agents/worker-toolbox.mjs', 'agents/install', 'components/webgw', 'runtime/harness', 'components/linux',
  'tests/fixed-chat.mjs', 'tests/correctness-chat.mjs', 'tests/q1/guest.mjs', 'tests/tool-roundtrips.mjs'];
const filename = '/d47-shared.txt';
function completed(result) {
  assert.equal(result.state, 'completed', JSON.stringify(result));
  assert.equal(result.exit_code, 0, JSON.stringify(result));
  assert.equal(result.truncated, false, 'lost part of the result');
  return result;
}
function text(result, expected) {
  const r = completed(result);
  assert.deepEqual(r.bytes ? Buffer.from(r.bytes) : Buffer.from(r.text), Buffer.from(expected));
  assert.equal(r.total_bytes, Buffer.byteLength(expected));
}
function* shellFast() {
  text(yield ['shell_run', ["printf 'first\\n'; printf 'last\\n' >&2", 30000, 60000, false]], 'first\nlast\n');
  return '短命令完整';
}
function* shellDeadline() {
  const job = yield ['shell_run', ["/bin/busybox sleep 0.3; printf 'done\\n'", 1, 60000, false]];
  assert.equal(job.state, 'running', JSON.stringify(job));
  const done = yield ['shell_output', [job.activity, 0, true]];
  assert.equal(done.activity, job.activity);
  text(done, 'done\n');
  return '已读取原活动结果';
}

const sleep = 'exec /bin/busybox sleep 300';
const cleanupLifetimeMs = 180_000;

function running(result) {
  assert.equal(result.state, 'running', JSON.stringify(result));
  assert.match(result.activity, /^activity_[0-9a-f]{32}$/);
  return result.activity;
}

function sameState(result, activity, state) {
  assert.equal(result.activity, activity, JSON.stringify(result));
  assert.equal(result.state, state, JSON.stringify(result));
}

function* shellCancel() {
  const id = running(yield ['shell_run', [sleep, 0, cleanupLifetimeMs, false]]);
  sameState(yield ['shell_cancel', [id]], id, 'cancelled');
  sameState(yield ['shell_output', [id, 0, true]], id, 'cancelled');
  return '已取消原活动';
}

function* jobLifetime() {
  const foreground = running(yield ['shell_run', [sleep, 1, 60000, false]]);
  const background = running(yield ['shell_run', [sleep, 0, 60000, false]]);
  assert.notEqual(foreground, background);
  sameState(yield ['shell_output', [foreground, 0, false]], foreground, 'running');
  sameState(yield ['shell_output', [background, 0, true]], background, 'timed_out');
  // The older foreground job must already be terminal at the newer background job's limit.
  sameState(yield ['shell_output', [foreground, 0, false]], foreground, 'timed_out');
  return '前后台作业寿命均已到期';
}

function* finishDelegation() {
  const first = running(yield ['shell_run', [sleep, 0, cleanupLifetimeMs, false]]);
  const second = running(yield ['shell_run', [sleep, 0, cleanupLifetimeMs, false]]);
  assert.notEqual(first, second);
  for (const id of [first, second]) {
    sameState(yield ['shell_output', [id, 0, false]], id, 'running');
  }
  return '委托已交付';
}

export async function inspectCleanup(guest, [task]) {
  const ids = task.outcomes.filter(o => o.tool === 'shell_run').map(o => o.activity);
  assert.equal(ids.length, 2);
  assert.equal(new Set(ids).size, 2);
  const observations = [];
  for (const id of ids) {
    await guest.sendLine(id);
    const line = await guest.expectLine(/^q046 activity /);
    guest.observe(line);
    observations.push([id, line]);
  }
  await guest.expectLine('q046 cleanup inspected');
  for (const [id, line] of observations) {
    const [, , actual, state, elapsedMs] = line.split(' ');
    assert.equal(actual, id, line);
    assert(Number(elapsedMs) >= 0 && Number(elapsedMs) < cleanupLifetimeMs, line);
    assert(['cancelled', 'absent'].includes(state), '委托交付后原作业仍未回收或异常结束：' + line);
  }
}
function* createPrivate(content) {
  const before = yield ['file_list', []];
  assert(!before.files.includes(filename), 'worker file already exists');
  completed(yield ['file_write', [filename, content]]);
  let file = yield ['file_read', [filename]];
  if (file.state === 'running') file = yield ['shell_output', [file.activity, 0, true]];
  text(file, content);
  return content;
}
function* latePath() {
  const path = '/d47-late.txt';
  let job = yield ['shell_run', ["printf 'begin\\n'; /bin/busybox cat " + path + "; printf 'end\\n'", 30000, 60000, false]];
  if (job.state === 'running') job = yield ['shell_output', [job.activity, 0, true]];
  assert.equal(job.state, 'missing', JSON.stringify(job));
  assert.equal(job.missing, path);
  const bound = yield ['file_bind', [path, '/seed.txt', 0]];
  assert.equal(bound.state, 'bound');
  const done = yield ['shell_output', [job.activity, 0, true]];
  assert.equal(done.activity, job.activity, 'resumption replaced the process');
  text(done, 'begin\nbody\nend\n');
  return '原活动已继续';
}
export function cases(name) {
  if (name === 'short') return [{title:'短命令', recipe:shellFast(), expected:'短命令完整'}];
  if (name === 'deadline') return [{title:'工具期限', recipe:shellDeadline(), expected:'已读取原活动结果'}];
  if (name === 'cancel') return [{title:'显式取消', recipe:shellCancel(), expected:'已取消原活动'}];
  if (name === 'lifetime') return [{title:'前后台作业寿命', recipe:jobLifetime(), expected:'前后台作业寿命均已到期'}];
  if (name === 'cleanup') return [{title:'委托结束', recipe:finishDelegation(), expected:'委托已交付'}];
  if (name === 'late') return [{title:'动态文件缺失', recipe:latePath(), expected:'原活动已继续',
    attachments:[{path:'seed.txt', bytes:[...Buffer.from('body\n')]}]}];
  assert.equal(name, 'file');
  return ['甲\nA\n', '乙\nB\n'].map(content => ({title:'写入私有文件', recipe:createPrivate(content), expected:content}));
}
export function roundtrip(name) {
  return async (boot, {directory}) => fixedBatch(boot, cases(name), {
    files: await workerToolbox(directory),
    ...(name === 'cleanup' ? {phase: 'test-tool-cleanup', afterGateway: inspectCleanup} : {}),
  });
}

const routes = {
  'tool-short': 'short',
  'tool-deadline': 'deadline',
  'tool-cancel': 'cancel',
  'tool-private-file': 'file',
  'tool-late-path': 'late',
  'tool-delegation-cleanup': 'cleanup',
  'tool-job-lifetime': 'lifetime',
};

export const toolScenarios = Object.entries(routes).map(([name, recipe]) => ({
  name, network: true, programFiles: true, memoryMiB: 512, diskMiB: 128,
  timeoutSeconds: recipe === 'lifetime' ? 135 : 90,
  ...(recipe === 'cleanup' ? { guestProbes: true } : {}),
  // Keep --touching selectors for changesets containing the former entry files.
  paths: [...paths, 'tests/fixtures/scenario-net', `tests/scenarios/${name}.mjs`,
    ...(recipe === 'cleanup' ? ['tests/guest-probes', 'components/activity'] : [])],
  runSequence: roundtrip(recipe),
}));
