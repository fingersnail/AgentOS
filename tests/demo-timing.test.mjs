import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { mkdtemp, readFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { promisify } from 'node:util';
import { demoIntervals, writeTimingTable } from './demo-timing.mjs';

const original = 'message_' + '7'.repeat(32);
const stages = ['received', 'routed', 'handoff', 'code-miss', 'code-fill', 'binding-miss', 'binding-fill',
  'published', 'current', 'click-received', 'interaction'];
const rows = stages.map((step, i) => ({ kind: 'timing', message: original, step,
  time_ns: String(10n ** 30n + BigInt(i) * 7n) }));
const host = new Map([['send', 100n], ['original', 101n], ['progress', 110n], ['publish', 115n],
  ['current', 118n], ['display', 124n], ['click', 125n], ['interaction', 128n], ['click-reply', 132n]]);

test('per-message durations keep guest, WebSocket and Firefox on their respective monotonic clocks', () => {
  const foreign = { ...rows[2], message: 'message_' + '9'.repeat(32), time_ns: '0' };
  const ws = demoIntervals([foreign, ...rows.toReversed()], { original }, host);
  const elapsed = (samples, clock, step) => samples.find(s => s.clock === clock && s.step === step)?.elapsed;
  assert.equal(elapsed(ws, 'guest', 'received_to_current'), 56n);
  assert.equal(elapsed(ws, 'host', 'publish_to_display'), 9n);
  assert.equal(elapsed(ws, 'host', 'click_to_interaction'), 3n);
  const fx = demoIntervals(rows, { original, firefoxTimes: { send: '0', original: '10', display: '70',
    click: '75', 'click-reply': '98' } }, new Map());
  assert.equal(elapsed(fx, 'firefox', 'send_to_display'), 70n);
  assert.equal(elapsed(fx, 'firefox', 'click_to_click-reply'), 23n);
});

test('a missing, foreign, duplicated, backwards or inexact guest timestamp fails the timing check', () => {
  const check = input => demoIntervals(input, { original }, host);
  assert.throws(() => check(rows.slice(1)), /missing guest timing/);
  assert.throws(() => check(rows.map(r => r.step === 'handoff' ? { ...r, message: 'unrelated' } : r)), /handoff/);
  assert.throws(() => check([...rows, rows[0]]), /duplicate/);
  assert.throws(() => check(rows.map(r => r.step === 'code-fill' ? { ...r, time_ns: '1' } : r)), /backwards/);
  assert.throws(() => check([{ ...rows[0], time_ns: 9007199254740992 }, ...rows.slice(1)]), /decimal/);
});

test('CSV reports count, total and integer mean for the completed trials and preserves a prior file on empty input', async t => {
  const dir = await mkdtemp(join(tmpdir(), 'agent-os-timing-test-'));
  t.after(() => rm(dir, { recursive: true, force: true }));
  const path = join(dir, 'demo results.csv');
  const first = demoIntervals(rows, { original }, host);
  const second = demoIntervals(rows, { original }, new Map([...host, ['display', 127n]]));
  await writeTimingTable(path, [['m4-demo', [...first, ...second]]]);
  const csv = await readFile(path, 'utf8');
  assert.match(csv, /^scenario,clock,step,count,total_ns,mean_ns,demo_trace\n/);
  assert.match(csv, /^m4-demo,guest,received_to_current,2,112,56,记录开启$/m);
  assert.match(csv, /^m4-demo,host,send_to_display,2,51,25,记录开启$/m);
  await assert.rejects(writeTimingTable(path, []), /no complete timing/);
  assert.equal(await readFile(path, 'utf8'), csv);
  await assert.rejects(promisify(execFile)(process.execPath,
    ['tests/run-scenarios.mjs', '--timings', path, 'boot']), /--timings requires m4-demo or m4-browser/);
  assert.equal(await readFile(path, 'utf8'), csv);
});
