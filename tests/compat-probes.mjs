import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';
import { ScenarioSkipped } from './qemu.mjs';

const exec = promisify(execFile);
const fixture = name => fileURLToPath(new URL('./fixtures/linux/' + name, import.meta.url));
export const paths = ['components/linux', 'base/src/domain', 'iface/domain', 'tests/fixtures/linux', 'tests/compat-probes.mjs'];

export function checkProbe(row, mode, observe) {
  const output = Buffer.from(row.bytes).toString('utf8').trimEnd().split('\n');
  const prerequisite = output.find(s => s.startsWith('affinity prerequisite: '));
  if (row.status === 77 && prerequisite) throw new ScenarioSkipped('前提未满足（D51） ' + prerequisite);
  const d52 = output.find(s => s.startsWith('d52 prerequisite: '));
  if (row.status === 77 && d52) throw new ScenarioSkipped('前提未满足 ' + d52);
  for (const line of output.filter(s => s.startsWith('reading '))) observe(line);
  assert.equal(row.status, 0, mode + ' exit status, output: ' + output.join('\n'));
  assert.equal(row.dropped, 0, 'lost Linux observation records');
  assert.equal(output.at(-1), 'ok ' + mode, 'guest output: ' + output.join('\n'));
}

export function probeSequence(source, modes, workers = 1, extraSources = [], measured = false) {
  return async (boot, { directory, signal }) => {
    const program = join(directory, 'probe');
    await exec(process.env.CC || 'gcc', ['-static', '-O2', '-Wall', '-Wextra', '-pthread',
      fixture(source), ...extraSources.map(fixture), '-o', program], { signal });
    const config = join(directory, 'case.json');
    for (const mode of modes) {
      const argv = ['/bin/case-program', mode];
      const files = { program, case: config };
      const bindings = { program: argv[0] };
      if (mode === 'smp-region') {
        files.region = join(directory, 'region.bin');
        await writeFile(files.region, Buffer.alloc(4096));
        bindings.region = '/data/region.bin';
      }
      await writeFile(config, JSON.stringify({ argv, envp: [], files: bindings,
        late: {}, workers, profile: false, ...(measured ? { d52: mode } : {}) }));
      const measuredMappings = measured && (mode === 'first-gib' || mode === 'fault-race');
      async function run(phase) {
        return boot(phase, async guest => {
          const line = await guest.expectLine(/^linux-compat: \{/, { reportMatch: false });
          const row = JSON.parse(line.slice('linux-compat: '.length));
          if (measured) {
            for (const [key, samples] of Object.entries(row.d52 ?? {})) {
              for (const value of Array.isArray(samples) ? samples : [samples]) {
                assert(Number.isSafeInteger(value) && value >= 0, key);
                guest.observe('d52 value ' + key + ' ' + value);
              }
            }
          }
          checkProbe(row, mode, value => guest.observe?.(value));
          await guest.expectLine('linux-compat: ok');
          if (phase === 'bench-linux-mappings') {
            const counts = await guest.expectLine(/^mapping-counts /);
            const match = /^mapping-counts pages=(\d+) new_mapping_invalidations=(\d+) new_mapping_nmis=(\d+) spurious_resumed=(\d+)$/.exec(counts);
            assert(match, counts);
            for (const [i,key] of ['added_pages', 'new_mapping_invalidations', 'new_mapping_nmis', 'spurious_resumed'].entries())
              if (!Object.hasOwn(row.d52 ?? {}, key)) guest.observe('d52 value ' + key + ' ' + match[i + 1]);
          }
        }, { files });
      }
      if (measuredMappings) {
        try { await run('bench-linux-mappings'); continue; }
        catch (error) {
          if (!(error instanceof ScenarioSkipped) || error.message !== 'kernel entry unavailable: bench-linux-mappings') throw error;
        }
      }
      await run('linux-compat');
    }
  };
}
