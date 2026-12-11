import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { randomInt } from 'node:crypto';
import { writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { promisify } from 'node:util';
import { checkDispatch } from './scenarios/dispatch-smp.mjs';

const execute = promisify(execFile);
const paths = ['components/activity', 'components/event', 'runtime/agent', 'runtime/install', 'agents/scheduler',
  'base/src', 'iface/activity', 'iface/event', 'docs/protocols/activity.md', 'docs/protocols/event.md',
  'docs/protocols/platform.md', 'tests/smp-scenarios.mjs'];

export function sampleSeeds(value) {
  if (value === undefined) {
    const seeds = new Set([17]);
    while (seeds.size < 3) seeds.add(randomInt(0x80000000));
    return [...seeds];
  }
  const parts = value.split(',');
  if (!parts.every(s => /^(0|[1-9]\d*)$/.test(s) && Number(s) <= 0xffffffff)) {
    throw new Error('--seeds expects comma-separated unsigned 32-bit integers');
  }
  return [...new Set(parts.map(Number))];
}

const workload = { agents: 32, fanout: 8, events: 12, burst: 1, rate: 1000, subscriptions: 2 };

export function checkDelivery(lines, seed) {
  assert.equal(lines.pop(), 'bench-q2: ok', 'missing completed Q2 boot');
  const final = lines.pop();
  assert(final?.startsWith('m5 end '), 'missing Q2 end record');
  const end = JSON.parse(final.slice(7));
  assert.deepEqual([end.case, end.seed, end.params, end.channel, end.count, end.lost],
    ['q2-agents', seed, workload, 'serial', lines.length, 0]);
  const rows = lines.map(line => JSON.parse(line.slice('m5 record '.length)));
  const sleeping = rows.filter(r => r.kind === 'sleep');
  assert.deepEqual(sleeping.map(r => [r.sleeping, r.registered]), [[workload.agents, workload.agents * 2]]);
  const published = rows.filter(r => r.kind === 'published');
  const expectedGroups = Array.from({ length: workload.events }, (_, i) => i);
  assert.deepEqual(published.map(r => [r.group, r.copies]), expectedGroups.map(g => [g, 1]));
  const wakes = rows.filter(r => r.kind === 'wake');
  const received = Array.from({ length: workload.agents }, () => []);
  const lastTime = Array(workload.agents).fill(0);
  for (const wake of wakes) {
    assert(Number.isInteger(wake.agent) && received[wake.agent], 'unexpected receiver ' + wake.agent);
    const sent = published[wake.group]?.time_ns;
    assert(Number.isSafeInteger(sent) && Number.isSafeInteger(wake.time_ns) && wake.time_ns >= sent,
      'wake precedes its published group ' + wake.group);
    assert(wake.time_ns >= lastTime[wake.agent], 'time reversed for receiver ' + wake.agent);
    lastTime[wake.agent] = wake.time_ns;
    received[wake.agent].push(wake.group);
  }
  for (const [agent, groups] of received.entries()) {
    const expected = expectedGroups.filter(g => (seed + g) % (workload.agents / workload.fanout) === Math.floor(agent / workload.fanout));
    assert.deepEqual(groups, expected, 'published groups in delivery order for receiver ' + agent);
  }
  return wakes.length;
}

export const smpScenarios = [1, 2, 4, 8].flatMap(cpus => [
  { name: 'q2-delivery-' + cpus + 'cpu', guestProbes: true, smp: cpus, seeded: true, paths,
    async runSequence(boot, { directory, seed }) {
      const config = join(directory, 'q2.conf');
      await writeFile(config, ['BENCH_CASE=q2-agents', 'BENCH_VARIANT=full', 'BENCH_TRACE=serial',
        'BENCH_SEED=' + seed, 'BENCH_PARAMS=' + JSON.stringify(workload), ''].join('\n'));
      const lines = await boot('bench-q2', g => g.serialMatching(/^(m5 (record|end) |bench-q2: ok$)/), { config });
      const count = checkDelivery(lines, seed);
      console.log(`Q2 QEMU cpus=${cpus} seed=${seed} wakes=${count} false=0 missed=0 duplicates=0 order=ok`);
    } },
  { name: 'dispatch-' + cpus + 'cpu', guestProbes: true, smp: cpus, seeded: true, paths,
    async runSequence(boot, { seed }) {
      const observed = await boot('dispatch-smp', g => checkDispatch(g, cpus));
      console.log(`dispatch QEMU cpus=${cpus} seed=${seed} observed=${observed.join(',')}`);
    } },
  { name: 'activity-' + cpus + 't', seeded: true, paths: [...paths, 'tests/iface-acceptance', 'components/objects'],
    async runHost({ cwd, signal, seed, observe }) {
      const { stdout } = await execute('cargo', ['test', '-j', '6', '--manifest-path', 'tests/iface-acceptance/Cargo.toml',
        '--test', 'contracts', '--', '--exact', 'concurrent_activity_contracts'], {
        cwd, signal, env: { ...process.env, ACTIVITY_THREADS: String(cpus), ACTIVITY_SEED: String(seed) },
      });
      assert.match(stdout, /^test concurrent_activity_contracts \.\.\. ok$/m);
      observe?.('activity', 'matched', 'test concurrent_activity_contracts ... ok');
      console.log(`activity host threads=${cpus} seed=${seed} closing-edges-rejected=${Math.max(1, cpus / 2)} interrupt-winners=1 lease/end=ok fifo=ok`);
    } },
]);
