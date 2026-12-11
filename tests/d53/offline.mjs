import { execFile } from 'node:child_process';
import { createHash } from 'node:crypto';
import { readFile } from 'node:fs/promises';
import { resolve } from 'node:path';
import { promisify } from 'node:util';
import { ScenarioSkipped } from '../qemu.mjs';

export function archived(name, kind) {
  const variable = {memory: 'D53_MEMORY_RUN', groups: 'D53_GROUP_RUN', websocket: 'D53_WS_RUN'}[kind];
  const owners = {memory: ['tests/q1', 'base'], groups: ['runtime/install', 'components/objstore'], websocket: ['tests/q1', 'components/webgw', 'components/net']};
  return { name: 'd53-' + name, explicitOnly: true, paths: ['tests/d53', ...owners[kind]],
    async runHost({ cwd, kernel, signal, observe }) {
      const index = process.env[variable] ?? (kind === 'websocket' ? process.env.D53_GROUP_RUN : undefined);
      if (!kernel || !index) throw new ScenarioSkipped('前提未满足，需要 --kernel 和 ' + variable + ' 原始 run.json');
      const sha = createHash('sha256').update(await readFile(kernel)).digest('hex');
      const { stdout } = await promisify(execFile)('python3', ['-B', '-m', 'd53.trace', kind,
        resolve(cwd, index.replace('{sha256}', sha)), sha], { cwd: cwd + '/tests', signal, maxBuffer: 32 * 1024 * 1024 });
      const row = JSON.parse(stdout);
      observe?.(name, 'checked', 'd53 source ' + JSON.stringify(row));
      for (const key of ['same_cpu_overlaps', 'migrations', 'ok_returns', 'notifications', 'calls'])
        if (key in row) observe?.(name, 'checked', 'd53 value ' + key + ' ' + row[key]);
      for (const entry of row.connections ?? []) observe?.(name, 'checked', 'd53 value read_waiters ' + entry.count);
      for (const sample of row.samples ?? [])
        for (const key of ['stack_pool_bytes', 'largest_free_bytes', 'heap_peak_bytes'])
          observe?.(name, 'checked', 'd53 value ' + key + ' ' + sample[key]);
      if (row.status !== 'PASS') throw new ScenarioSkipped('前提未满足，' + row.reason);
      observe?.(name, 'checked', 'd53 checked ' + name);
    } };
}
