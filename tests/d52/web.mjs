import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { readFile, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { promisify } from 'node:util';
import { workerToolbox } from '../host/agents/worker-toolbox.mjs';
import { fixedBatch } from '../fixed-chat.mjs';
import { guestModelPort } from '../guest-model.mjs';

const common = { network: true, programFiles: true, smp: 8, memoryMiB: 1024, diskMiB: 128, timeoutSeconds: 180,
  paths: ['tests/host/agents/worker-toolbox.mjs', 'agents/install', 'components/webgw', 'runtime/harness', 'components/linux'] };

export function measuredBoot(boot, directory, mode) {
  return async (phase, run, options = {}) => {
    const config = join(directory, 'd52-gateway.cfg');
    const port = guestModelPort.getStore();
    const model = port ? 'MODEL_BASE_URL=http://10.0.2.2:' + port + '/v1\nMODEL_NAME=mock\n' : '';
    await writeFile(config, model + 'D52_MEASURE=' + mode + '\n');
    let pending = '', observe;
    return boot(phase, guest => { observe = guest.observe; return run(guest); }, { ...options, config,
      onUart(chunk) {
        const lines = (pending + Buffer.from(chunk).toString()).split('\n');
        pending = lines.pop();
        for (const row of lines) if (row.startsWith('d52 value ')) observe?.(row.trimEnd());
      } });
  };
}

async function cpuTicks(paths) {
  return Promise.all(paths.map(async path => {
    const stat = await readFile(path, 'utf8');
    const fields = stat.slice(stat.lastIndexOf(')') + 2).split(' ');
    const ticks = Number(fields[11]) + Number(fields[12]);  // proc fields 14 and 15
    assert(Number.isSafeInteger(ticks) && ticks >= 0, 'invalid vCPU execution time');
    return ticks;
  }));
}

async function idleCpuWindow(guest) {
  try {
    const tids = await guest.vcpuThreads();
    assert.equal(new Set(tids).size, common.smp);
    assert(tids.length === common.smp && tids.every(t => Number.isSafeInteger(t) && t > 0));
    const status = await readFile('/proc/' + tids[0] + '/status', 'utf8');
    const group = /^Tgid:\s+(\d+)$/m.exec(status);
    assert(group, 'missing QEMU process ID');
    const paths = tids.map(tid => '/proc/' + group[1] + '/task/' + tid + '/stat');
    const hz = Number((await promisify(execFile)('getconf', ['CLK_TCK'])).stdout);
    assert(Number.isSafeInteger(hz) && hz > 0);
    const before = await cpuTicks(paths);
    return async () => {
      const after = await cpuTicks(paths);
      guest.observe('d52 value host_clock_hz ' + hz);
      after.forEach((value, cpu) => {
        const ticks = value - before[cpu];
        assert(ticks >= 0, 'vCPU execution time moved backwards');
        guest.observe('d52 value host_cpu_ticks_cpu' + cpu + ' ' + ticks);
        guest.observe('d52 value host_cpu_ns_cpu' + cpu + ' ' + Math.round(ticks * 1e9 / hz));
      });
    };
  } catch (error) {
    guest.observe('d52 host vCPU time unavailable ' + error.message);
  }
}

const idle = { ...common, name: 'd52-gateway-idle',
  async runSequence(boot, { directory, signal }) {
    await measuredBoot(boot, directory, 'idle')('m4-demo', async guest => {
      await guest.expectLine('webgw: ready');
      const resolveStart = process.hrtime.bigint();
      await guest.resolveGateway();
      const resolveNs = process.hrtime.bigint() - resolveStart;
      guest.observe('d52 value gateway_port_resolve_ns ' + resolveNs);
      const finishCpuWindow = await idleCpuWindow(guest);
      const start = process.hrtime.bigint();
      await delay(60_000, undefined, { signal });
      try { await finishCpuWindow?.(); }
      catch (error) { guest.observe('d52 host vCPU time unavailable ' + error.message); }
      const request = process.hrtime.bigint();
      const page = await guest.http('/');
      const headers = process.hrtime.bigint();
      const body = await page.text();
      const end = process.hrtime.bigint();
      assert.equal(page.status, 200);
      assert.match(body, /<textarea\b/i);
      guest.observe('d52 value first_request_ns ' + (end - request));
      guest.observe('d52 value request_to_headers_ns ' + (headers - request));
      guest.observe('d52 value headers_to_body_end_ns ' + (end - headers));
      guest.observe('d52 value idle_window_ns ' + (request - start));
      await guest.sendLine('quit');
      await guest.expectLine('m4-demo: ok');
    });
  } };

const inputs = [
  ['file_write', ['/d52.txt', 'old\nold\n']],
  ['file_read', ['/d52.txt']],
  ['file_edit', ['/d52.txt', 'old', 'new']],
  ['file_read', ['/d52.txt']],
  ['file_edit', ['/d52.txt', 'absent', 'replacement']],
  ['file_read', ['/d52.txt']],
  ['file_edit', ['/d52.txt', 'old\nold', 'edited']],
  ['file_read', ['/d52.txt']],
  ['file_write', ['/d52.txt', '']],
  ['file_read', ['/d52.txt']],
];

function* files(results) {
  for (const [tool, args] of inputs) {
    let reply = yield [tool, args];
    const activity = reply.activity;
    if (reply.state === 'running') reply = yield ['shell_output', [activity, 0, true]];
    assert.equal(reply.activity, activity);
    const { state, text, exit_code, truncated } = reply;
    results.push({ tool, args, state, text, exit_code, truncated });
  }
  return 'd52-files-complete';
}

const tools = { ...common, name: 'd52-file-tools',
  async runSequence(boot, { directory }) {
    const results = [];
    await fixedBatch(measuredBoot(boot, directory, 'tools'), [
      { title: '检查读写和单次编辑的返回', expected: 'd52-files-complete', recipe: files(results) },
    ], { files: await workerToolbox(directory), async afterGateway(guest) {
      guest.observe('d52 file results ' + JSON.stringify(results));
      const reference = JSON.parse(await readFile(new URL('./file-reference.json', import.meta.url), 'utf8'));
      assert.deepEqual(results, reference, 'file tool outputs versus 0ba4ff6');
    } });
  } };
export const gatewayCases = [idle, tools];
