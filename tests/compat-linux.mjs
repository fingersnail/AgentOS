import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';

const fixture = fileURLToPath(new URL('./fixtures/linux/compat-case.py', import.meta.url));

export function checkCompat(row, reference, late) {
  assert.equal(row.status, reference.status, 'Linux process exit status');
  assert.deepEqual(row.bytes, reference.bytes, 'merged stdout/stderr bytes from the same ELF and input');
  assert.equal(row.dropped, 0, 'lost guest records');
  for (const path of late) assert(row.missing.includes(path), 'missing expected late binding ' + path);
}

export function compatSequence(name) {
  return async (boot, { directory, signal }) => {
    const { stdout } = await promisify(execFile)('python3', ['-B', fixture, name, directory], { signal });
    const { files, references, late } = JSON.parse(stdout);
    await boot('linux-compat', async guest => {
      let parallel = false;
      for (const [index, reference] of references.entries()) {
        const line = await guest.expectLine(/^linux-compat: \{/);
        const row = JSON.parse(line.slice('linux-compat: '.length));
        checkCompat(row, reference, index === 0 ? late : []);
        if (name === 'threads') {
          const profile = row.profile;
          parallel ||= profile.storage.max_mm_runners >= 2 && Object.keys(profile.cpus).length >= 2;
        }
      }
      if (name === 'threads') assert(parallel, 'two threads of the same process must run simultaneously');
      await guest.expectLine('linux-compat: ok');
    }, { files });
  };
}
