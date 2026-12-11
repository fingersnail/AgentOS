import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { createHash } from 'node:crypto';
import { readFile, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';
import { kernelFeatures } from '../linux.mjs';
import { ScenarioSkipped } from '../qemu.mjs';

const exec = promisify(execFile);
const source = fileURLToPath(new URL('../fixtures/linux/d53_compat.c', import.meta.url));
export function linuxScenario(mode) {
  const workers = Number(/^(?:faults|syscalls)-([1248])$/.exec(mode)?.[1] ?? 4);
  return {
    kernelFeatures, programFiles: true, smp: workers, memoryMiB: /1g$/.test(mode) ? 4096 : 1024,
    timeoutSeconds: /1g$/.test(mode) ? 320 : 60,
    async runSequence(boot, { directory, signal }) {
      const program = join(directory, 'case-program');
      await exec(process.env.CC || 'gcc', ['-static', '-O2', '-pthread', '-Wall', '-Wextra', source, '-o', program], { signal });
      const sha256 = createHash('sha256').update(await readFile(program)).digest('hex');
      const files = { program, case: join(directory, 'case.json') };
      const bindings = { program: '/bin/case-program' };
      for (let lane = 0; lane < (mode.startsWith('file-') ? 1 : mode === 'mixed' ? 2 : 0); lane++) {
        const bytes = Buffer.alloc(mode === 'mixed' ? 1 : 1048576, 0x5a);
        await writeFile(join(directory, 'input' + lane), bytes);
        files['initial' + lane] = join(directory, 'initial' + lane);
        await writeFile(files['initial' + lane], bytes);
        bindings['initial' + lane] = '/data/input' + lane;
      }
      const host = await exec(program, [mode, join(directory, 'input')], { signal, timeout: 90000 });
      const meaningful = out => out.trimEnd().split('\n').filter(line => !line.startsWith('d53 value '));
      assert.equal(meaningful(host.stdout).at(-1), 'ok ' + mode, 'Linux reference did not complete');
      await writeFile(files.case, JSON.stringify({ argv: [bindings.program, mode, '/data/input'], envp: [],
        files: bindings, late: {}, workers, d53: mode }));
      await boot('linux-compat', async guest => {
        guest.observe('d53 host ' + JSON.stringify({ sha256, stdout: host.stdout, status: 0 }));
        const line = await guest.expectLine(/^linux-compat: \{/, { reportMatch: false });
        const row = JSON.parse(line.slice('linux-compat: '.length));
        const stdout = Buffer.from(row.bytes).toString();
        guest.observe('d53 guest ' + JSON.stringify({ status: row.status, stdout }));
        for (const reading of stdout.trimEnd().split('\n').filter(s => s.startsWith('d53 value '))) guest.observe(reading);
        for (const [key, values] of Object.entries(row.d53 ?? {}))
          for (const v of [values].flat()) if (v != null) guest.observe('d53 value ' + key + ' ' + v);
        if (row.unobserved_cow_window) guest.observe('d53 unobserved ' + row.unobserved_cow_window);
        if (row.dropped) guest.observe('d53 capture-lost ' + row.dropped);
        if (row.status === 77) throw new ScenarioSkipped('前提未满足 ' + stdout);
        assert.equal(row.status, 0, mode + ' guest status, output ' + stdout);
        assert.deepEqual(meaningful(stdout), meaningful(host.stdout), mode + ' Linux stdout');
        await guest.expectLine('linux-compat: ok');
        guest.observe('d53 checked linux-reference');
      }, { files });
    },
  };
}
