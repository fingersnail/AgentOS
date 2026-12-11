import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import { fileURLToPath } from 'node:url';
import test from 'node:test';
import { checkLinux, readLinuxResult } from './linux.mjs';
import { checkCompat } from './compat-linux.mjs';
import { runScenario, ScenarioSkipped } from './qemu.mjs';
import * as hello from './scenarios/linux-hello.mjs';

const sha = 'a'.repeat(64);
const base = { program_sha256: sha, exit_code: 0, ring: 3, activity: 'activity_' + '1'.repeat(32), agent: 'agent_' + '2'.repeat(32) };

test('Linux ELF comparison preserves binary bytes, exit status and late bindings', () => {
  const reference = { bytes: [0, 10, 255], status: 0 };
  const row = { ...reference, missing: ['/data/input'], dropped: 0 };
  checkCompat(row, reference, ['/data/input']);
  assert.throws(() => checkCompat({ ...row, bytes: [0, 10] }, reference, []), /bytes/);
  assert.throws(() => checkCompat({ ...row, status: 1 }, reference, []), /exit status/);
  assert.throws(() => checkCompat(row, reference, ['/bin/other']), /late binding/);
});

test('D18 forwards the just-built ELF and per-run argv to the host launcher fixture', async t => {
  const runner = fileURLToPath(new URL('./fixtures/qemu.mjs', import.meta.url));
  try {
    await runScenario('linux-hello', hello, { timeoutMs: 6000, runner, kernel: runner, cwd: process.cwd() });
  } catch (error) {
    if (!(error instanceof ScenarioSkipped)) throw error;
    t.skip(error.message);
  }
});

test('Linux file-view checks reject a different ELF and a retry on a different instruction', () => {
  const path = '/data/ready.txt', pc = '0x1010';
  const record = { ...base, stdout: 'means written\n', files: { '/data/means.csv': 'A,3\nB,6\n' },
    wait: { path, pc, activity: base.activity }, bound: { path, bytes: 'ready\n' },
    retry: { path, pc, activity: base.activity, fd: 3 } };
  checkLinux('linux-libc', record, sha);
  assert.throws(() => checkLinux('linux-libc', record, 'b'.repeat(64)), /SHA-256/);
  assert.throws(() => checkLinux('linux-libc', { ...record, retry: { ...record.retry, pc: '0x1020' } }, sha), /original syscall/);
});

test('BusyBox must return the bytes from all three applets in order', async () => {
  const csv = await readFile(new URL('./fixtures/linux/input.csv', import.meta.url), 'utf8');
  const run = tail => checkLinux('linux-busybox', { ...base, stdout: csv + tail }, sha, csv);
  run('      4\nA 3\nB 6\n');
  assert.throws(() => run('3\nA 3\nB 6\n'), /wc -l/);
  assert.throws(() => run('4\nA 3\n'), /awk/);
});

test('the public Linux output row belongs to the activity that ran the supplied program', () => {
  const name = 'linux-hello', prefix = name + ': ';
  const row = prefix + 'activity=' + base.activity + ' exit=0 output=region_' + '3'.repeat(32) +
    ' stdout=' + JSON.stringify('hello from static ELF\n') + ' counts={}';
  const read = (record, line) => readLinuxResult(name, [prefix + JSON.stringify(record), line, prefix + 'ok']);
  checkLinux(name, read(base, row), sha);
  assert.throws(() => read(base, row.replace(base.activity, 'activity_' + '9'.repeat(32))), /one Linux result/);
  assert.throws(() => read({ ...base, stdout: 'other program' }, row), /stdout differs/);
  assert.throws(() => readLinuxResult(name, [row, prefix + 'ok']), /D18 execution record/);
});
