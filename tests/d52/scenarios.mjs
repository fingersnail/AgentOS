import assert from 'node:assert/strict';
import { mkdir, writeFile } from 'node:fs/promises';
import { execFile } from 'node:child_process';
import { promisify } from 'node:util';
import { fileURLToPath } from 'node:url';
import { join } from 'node:path';
import { ScenarioSkipped } from '../qemu.mjs';
import { probeSequence } from '../compat-probes.mjs';
import { kernelFeatures } from '../linux.mjs';
import { gatewayCases } from './web.mjs';
import { measuredScenario } from './telemetry.mjs';

const paths = ['tests/d52', 'tests/guest-probes', 'tests/fixtures/linux/d52_vm.c'];
const flowParams = { guestProbes: true, smp: 8, memoryMiB: 768, diskMiB: 64, programFiles: true };
const turnFields = new Map([['manifest_bytes', 'manifest_bytes'],
  ['dirty_pages', 'committed_dirty_pages']]);
const line = /^(?:d52 |agent\.turn (?:manifest_bytes|dirty_pages|ready_carrier_entry|lost) |test-d52-[\w-]+: ok|.*panicked at |panic:|unknown scenario)/;

function publicationReadings(turns, begin, end) {
  const totals = new Map();
  for (const turn of turns) {
    const field = turnFields.get(turn.phase);
    if (field && begin <= turn.begin && turn.end <= end)
      totals.set(field, (totals.get(field) ?? 0) + turn.value);
  }
  return totals;
}

export async function records(guest) {
  let missing;
  const turns = [], observed = new Set();
  for (;;) {
    const row = await guest.expectLine(line, { reportMatch: false });
    if (row.startsWith('agent.turn ')) {
      const [, phase, id, , begin, end, value] = row.split(' ');
      assert.notEqual(phase, 'lost', 'incomplete component turn capture');
      const turn = { phase, id, begin: Number(begin), end: Number(end), value: Number(value) };
      assert([turn.begin, turn.end, turn.value].every(Number.isSafeInteger) && turn.end >= turn.begin, row);
      turns.push(turn);
      continue;
    }
    guest.observe(row);
    if (row.startsWith('d52 value ')) observed.add(row.split(' ')[2]);
    if (row.startsWith('d52 window ')) {
      const [begin, end] = row.split(' ').slice(2).map(Number);
      for (const [field,value] of publicationReadings(turns, begin, end))
        if (!observed.has(field)) guest.observe('d52 value ' + field + ' ' + value);
    }
    if (row.startsWith('d52 wake-window ')) {
      const [begin, end] = row.split(' ').slice(2).map(Number);
      for (const item of turns.filter(t => t.phase === 'ready_carrier_entry' && begin <= t.begin && t.end <= end))
        guest.observe(['d52 carrier', item.begin, item.end, item.value, item.id].join(' '));
    }
    if (row.startsWith('d52 missing ')) missing = row.slice(12);
    if (row.startsWith('d52 fail ')) assert.fail(row);
    if (row.startsWith('d52 stack ')) {
      const [, , top, size] = row.split(' ');
      assert.deepEqual(await guest.stackPages(top, size), [true, true, false], 'usable stack and guard page');
      await guest.sendLine('g');
    }
    if (row.startsWith('unknown scenario')) throw new ScenarioSkipped('前提未满足，所选 ELF 缺测试场景 ' + row);
    assert(!row.includes('panicked at ') && !row.startsWith('panic:'), row);
    if (row.endsWith(': ok')) return missing;
  }
}

function flow(mode, entry = 'test-d52-flow') {
  const wake = mode.startsWith('wake-');
  const profiled = wake || ['one', 'half', 'all'].includes(mode);
  const features = [profiled && 'turn-profile', wake && 'paging-trace',
    mode === 'dispatch' && kernelFeatures].filter(Boolean).join(',');
  return { name: 'd52-' + mode, ...flowParams, kernelFeatures: features, network: mode === 'stack',
    async runSequence(boot, { directory, signal }) {
      const spec = join(directory, 'workload');
      const files = { 'test-d52': spec };
      if (profiled) {
        files['q1-trace.json'] = join(directory, 'enable-turns.json');
        await writeFile(files['q1-trace.json'], JSON.stringify(wake ? { defer_turn_output: true } : {}));
      }
      const gaps = [];
      for (const load of wake ? ['idle', 'busy'] : ['normal']) {
        await writeFile(spec, [mode, 17, load].join(' '));
        const capture = join(process.env.AGENT_OS_D52_RAW || directory, mode, load);
        const env = wake ? { AGENT_OS_WAKE_CAPTURE: capture, AGENT_OS_BASE_WAKE_STEAL: '1' } : {};
        if (profiled) env.AGENT_OS_TURN_PROFILE_COSTS = '1';
        const callbacks = new Map(), intervals = [];
        let observe;
        const missing = await boot(entry, guest => {
          observe = guest.observe;
          return records({ ...guest, observe(row) {
            observe(row);
            if (row.startsWith('d52 interval ')) {
              const [, , , end, cpu, id] = row.split(' ');
              callbacks.set(id, [Number(end), Number(cpu)]);
            }
            if (row.startsWith('d52 carrier ')) intervals.push(row.split(' ').slice(2));
          } });
        }, { files, env });
        if (missing) gaps.push(load + ' ' + missing);
        if (wake && callbacks.size) {
          const joined = [];
          const seen = new Set();
          for (const [start, end, cpu, id] of intervals) {
            if (!callbacks.has(id)) continue;
            const [callback, actualCpu] = callbacks.get(id);
            assert(!seen.has(id) && Number(end) <= callback && Number(cpu) === actualCpu, 'ambiguous carrier entry for ' + id);
            seen.add(id);
            joined.push([Number(start), Number(end), Number(cpu)]);
          }
          if (joined.length !== callbacks.size) gaps.push(load + ' ready_carrier_entry ' + joined.length + '/' + callbacks.size);
          await mkdir(capture, { recursive: true });
          await writeFile(join(capture, 'intervals.json'), JSON.stringify(joined));
          const script = fileURLToPath(new URL('./wake.py', import.meta.url));
          const { stdout } = await promisify(execFile)('python3', ['-B', script, capture], { signal });
          const readings = JSON.parse(stdout);
          for (const [key,value] of readings) observe('d52 value ' + key + ' ' + value);
          const classified = readings.filter(([key]) => key.startsWith('ready_')).length;
          if (classified !== joined.length) gaps.push(load + ' HLT timeline ' + classified + '/' + joined.length);
        }
      }
      if (gaps.length) throw new ScenarioSkipped('前提未满足 ' + gaps.join(', '));
      if (mode === 'dispatch') await probeSequence('d52_vm.c', ['affinity-mask'], 8)(boot, { directory, signal });
    } };
}

function linux(mode, modes, workers, memoryMiB, source = 'd52_vm.c') {
  return { name: 'd52-' + mode, kernelFeatures, smp: workers, programFiles: true, memoryMiB,
    timeoutSeconds: mode === 'first-gib' ? 600 : 75,
    runSequence: probeSequence(source, modes, workers, [], true) };
}

export const d52Scenarios = [
  ...['same-page', 'two-pages', 'indexed', 'boundary', 'interface', 'one', 'half', 'all',
      'reader-writer', 'shared-read', 'writer-fifo'].map(mode => flow(mode)),
  ...['wake-chain', 'wake-subscription', 'wake-child', 'dispatch', 'stack'].map(mode => flow(mode, 'test-d52-scheduler')),
  linux('first-gib', ['first-gib'], 2, 4096), linux('fault-race', ['fault-race'], 4, 1024),
  linux('pcid', ['pcid'], 2, 768), linux('mapping-change', ['smp-unmap', 'smp-protect'], 2, 768, 'smp_vm.c'),
  ...gatewayCases,
].map(s => measuredScenario({ ...s, explicitOnly: true, optionalEntry: true, paths: [...paths, ...(s.paths ?? [])] }));
