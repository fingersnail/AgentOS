import assert from 'node:assert/strict';
import { mkdtemp, rename, rm, writeFile } from 'node:fs/promises';
import { dirname, join } from 'node:path';

const guestStages = ['received', 'routed', 'handoff', 'code-miss', 'code-fill', 'binding-miss',
  'binding-fill', 'published', 'current', 'click-received', 'interaction'];
const wsIntervals = [['send', 'original'], ['send', 'progress'], ['send', 'display'], ['publish', 'display'],
  ['current', 'display'], ['click', 'interaction'], ['interaction', 'click-reply']];
const firefoxIntervals = [['send', 'original'], ['original', 'display'], ['send', 'display'], ['click', 'click-reply']];

function timestamp(value, name) {
  assert(typeof value === 'string' && /^(?:0|[1-9]\d*)$/.test(value), 'expected decimal nanoseconds at ' + name);
  return BigInt(value);
}

export function demoIntervals(rows, browser, hostTimes) {
  const guest = new Map();
  for (const row of rows) {
    if (row.kind !== 'timing' || row.message !== browser.original || !guestStages.includes(row.step)) continue;
    assert(!guest.has(row.step), 'duplicate timing for original message at ' + row.step);
    guest.set(row.step, timestamp(row.time_ns, row.step));
  }
  const samples = [];
  function interval(clock, times, start, end) {
    assert(times.has(start) && times.has(end), 'missing ' + clock + ' timing from ' + start + ' to ' + end);
    const elapsed = times.get(end) - times.get(start);
    assert(elapsed >= 0n, clock + ' time went backwards from ' + start + ' to ' + end);
    samples.push({ clock, step: start + '_to_' + end, elapsed });
  }
  for (let i = 1; i < guestStages.length; i++) interval('guest', guest, guestStages[i - 1], guestStages[i]);
  interval('guest', guest, 'received', 'current');
  if (browser.firefoxTimes) {
    const stamps = new Map(Object.entries(browser.firefoxTimes).map(([name, ns]) => [name, timestamp(ns, name)]));
    for (const [start, end] of firefoxIntervals) interval('firefox', stamps, start, end);
  } else {
    for (const [start, end] of wsIntervals) interval('host', hostTimes, start, end);
  }
  return samples;
}

export async function writeTimingTable(path, scenarios) {
  const lines = ['scenario,clock,step,count,total_ns,mean_ns,demo_trace'];
  for (const [name, samples] of scenarios) {
    const totals = new Map();
    for (const { clock, step, elapsed } of samples) {
      const key = clock + ',' + step;
      const row = totals.get(key) ?? { count: 0n, total: 0n };
      row.count++;
      row.total += elapsed;
      totals.set(key, row);
    }
    for (const [key, { count, total }] of totals) {
      lines.push([name, key, count, total, total / count, '记录开启'].join(','));
    }
  }
  assert(lines.length > 1, 'no complete timing samples');
  const dir = await mkdtemp(join(dirname(path), '.agent-os-timings-'));
  try {
    const tmp = join(dir, 'timings.csv');
    await writeFile(tmp, lines.join('\n') + '\n', { mode: 0o600 });
    await rename(tmp, path);
  } finally { await rm(dir, { recursive: true, force: true }); }
}
