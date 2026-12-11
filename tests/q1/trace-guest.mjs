import { closeSync, openSync, writeSync } from 'node:fs';
import { execFile } from 'node:child_process';
import { appendFile, mkdir, open, readFile, writeFile } from 'node:fs/promises';
import { join, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { promisify } from 'node:util';
import { runScenario, ScenarioSkipped } from '../qemu.mjs';

import { vcpuWindow } from './vcpu-window.mjs';

const root = fileURLToPath(new URL('../../', import.meta.url));
const exec = promisify(execFile);
export function traceScenario(file, output, config, stats, env, agents = 3) {
  const memoryMiB = agents >= 100 ? 1024 : 128;
  const smp = 8;
  return {
    programFiles: true, network: true, smp, diskMiB: agents >= 100 ? 512 : 64,
    memoryMiB, onHostStats: stats,
    async runSequence(boot, { directory }) {
      if (!file) throw new ScenarioSkipped('set Q1_WAKE_TRACE to the two-group D31 fixture');
      const folder = output || directory;
      await mkdir(folder, { recursive: true });
      if (agents === 10000)
        await writeFile(join(folder, 'd53-guest.json'), JSON.stringify({vcpus:smp, memory_mib:memoryMiB, identities:agents}));
      const paging = process.env.D55_TRACE_PAGING === '1';
      let bootConfig = config;
      const supplied = config ? await readFile(config, 'utf8') : '';
      const cpuProfile = /^profile=cpu\s*$/m.test(supplied);
      const counters = {};
      const hasPolicy = /^\s*SCHEDULER_POLICY\s*=/m.test(supplied);
      if (paging || !hasPolicy) {
        bootConfig = join(directory, 'q1-trace-boot.cfg');
        await writeFile(bootConfig, supplied + (supplied.endsWith('\n') ? '' : '\n') +
          (hasPolicy ? '' : 'SCHEDULER_POLICY=dependency\n') +
          (paging ? 'D55_TRACE_PAGING=1\n' : ''), { mode: 0o600 });
      }
      const actual = join(folder, 'wakes.jsonl');
      const wakes = await open(actual, 'wx');
      let finished;
      let first, summary;
      const uart = paging ? openSync(join(folder, 'd55-uart.log'), 'wx') : undefined;
      const pagingLines = [];
      let tail = '';
      function recordUart(chunk) {
        writeSync(uart, chunk);
        const lines = (tail + chunk.toString('latin1')).split('\n');
        tail = lines.pop();
        for (const line of lines) {
          if (line.startsWith('d55 trace ')) pagingLines.push(line.trimEnd());
        }
      }
      try {
        await boot('bench-q1-trace', async g => {
          const sample = await vcpuWindow(env, 8, g.vcpuThreads);
          await g.expectLine('q1 trace: start');
          sample?.('start');
          first = Number(process.hrtime.bigint());
          for (;;) {
            const line = await g.expectLine(/^q1 trace \{|^agent\.finished \{|^bench-q1-trace: ok$|^base-profile trace_replay /);
            if (line === 'bench-q1-trace: ok') break;
            if (line.startsWith('base-profile trace_replay ')) {
              const [, , field, ...values] = line.trimEnd().split(/\s+/);
              if (!cpuProfile || field in counters || values.length !== (field === 'wall' ? 1 : 2) ||
                  values.some(v => !/^\d+$/.test(v) || !Number.isSafeInteger(Number(v)))) {
                throw new Error('invalid replay CPU profile row: ' + line);
              }
              counters[field] = field === 'wall' ? {ns: Number(values[0])} : {calls: Number(values[0]), ns: Number(values[1])};
              continue;
            }
            if (line.startsWith('agent.finished ')) {
              finished ??= await open(join(folder, 'finished.jsonl'), 'wx');
              await finished.write(line.slice('agent.finished '.length) + '\n');
              continue;
            }
            const row = JSON.parse(line.slice(9));
            if (row.kind === 'wake') await wakes.write(line.slice(9) + '\n');
            if (row.kind === 'memory' && agents === 10000)
              await appendFile(join(folder, 'd53-memory.jsonl'), JSON.stringify(row) + '\n');
            if (row.kind === 'progress' || row.kind === 'error')
              await writeFile(join(folder, row.kind + '.json'), JSON.stringify(row));
            if (row.kind === 'turn-failed' || row.kind === 'model-attempt')
              await appendFile(join(folder, 'exceptions.jsonl'), line.slice(9) + '\n');
            if (row.kind === 'summary') {
              if (summary) throw new Error('duplicate trace summary');
              summary = { ...row, host_start_ns:first, host_end_ns:Number(process.hrtime.bigint()) };
              sample?.('end');
              await writeFile(join(folder,'guest-summary.json'),JSON.stringify(summary));
            }
          }
        }, { files: { 'q1-trace.json': resolve(file) }, config: bootConfig, env,
          onUart: paging ? recordUart : undefined });
        if (tail.startsWith('d55 trace ')) pagingLines.push(tail.trimEnd());
        if (pagingLines.length) {
          if (pagingLines.length !== 1 || !/^d55 trace swap_outs=\d+$/.test(pagingLines[0]))
            throw new Error('invalid or duplicate D55 pager observation');
          await writeFile(join(folder, 'd55-paging.json'), JSON.stringify({swap_outs: Number(pagingLines[0].split('=')[1])}));
        }
      } finally {
        if (uart !== undefined) closeSync(uart);
        await finished?.close();
        await wakes.close();
      }
      if (!summary) throw new Error('missing measured trace summary');
      if (cpuProfile) {
        for (const field of ['wall', 'alloc', 'free', 'grow', 'frames', 'clock', 'switch', 'remote_wake', 'block_read', 'block_write']) {
          if (!(field in counters)) throw new Error('missing replay CPU profile field: ' + field);
        }
        await writeFile(join(folder, 'cpu-profile.json'), JSON.stringify({profile: 'cpu', agents, counters}));
      }
      const checker = [join(root,'tests/q1_trace.py'),'check','--trace',resolve(file),'--observations',actual,
        '--out',join(folder,'wake-check.json')];
      const input = JSON.parse(await readFile(file,'utf8'));
      const turns = input.copies.reduce((n,c) => n + input.groups[c.template].turns.length, 0);
      if (!input.regression_groups) checker.push('--allow-empty');
      await exec('python3', checker, { cwd:root });
      if (summary.route_plan_sha256 !== input.route_plan_sha256 || summary.completed_turns !== turns || summary.failed_turns)
        throw new Error('measured route digest or successful turn count differs from the workload');
      return summary;
    }
  };
}

if (process.argv[1] && pathToFileURL(resolve(process.argv[1])).href === import.meta.url) {
  const spec = JSON.parse(await readFile(process.argv[2],'utf8'));
  let host;
  try {
    await runScenario('q1-trace', traceScenario(spec.trace, spec.out, spec.config, s => { host=s; }, spec.env, spec.agents),
      { cwd:root, runner:spec.runner || join(root,'tools/run-qemu.sh'), timeoutMs:spec.timeout_s*1000, kernel:spec.kernel });
  } catch (err) {
    console.error(err.message);
    process.exitCode = err instanceof ScenarioSkipped ? 77 : 1;
  } finally {
    if (host) await writeFile(join(spec.out,'qemu-host.json'),JSON.stringify(host));
  }
}
