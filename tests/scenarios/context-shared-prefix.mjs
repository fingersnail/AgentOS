import assert from 'node:assert/strict';
import { writeFile } from 'node:fs/promises';
import { join } from 'node:path';

export const guestProbes = true;
export async function runSequence(boot, { directory }) {
  const config = join(directory, 'context.cfg');
  const owners = 4;
  await writeFile(config, 'CONTEXT_AGENTS=' + owners + '\nCONTEXT_MAX_ROUNDS=50\nagentos.context_sharing=1\n');
  const counts = [];
  let partial = '';
  await boot('bench-context-scale', async guest => {
    const row = async () => JSON.parse((await guest.expectLine(/^context-scale \{/)).slice('context-scale '.length));
    const setup = await row();
    assert.deepEqual([setup.agents, setup.share, setup.prefix_bytes], [owners, true, 32000]);
    for (const depth of [1, 5, 20, 50]) {
      for (let owner = 0; owner < owners; owner++) {
        const sample = await row();
        assert.deepEqual([sample.depth, sample.owner], [depth, owner]);
      }
      const summary = await row();
      assert.deepEqual([summary.depth, summary.samples, summary.sleeping], [depth, owners, owners]);
    }
    await guest.expectLine('bench-context-scale: ok');
  }, { config, onUart(chunk) {
    const lines = (partial + chunk.toString('latin1')).split('\n');
    partial = lines.pop();
    for (const line of lines) {
      if (line.startsWith('context-shared-prefix ')) counts.push(line.trimEnd());
    }
  } });
  if (partial.startsWith('context-shared-prefix ')) counts.push(partial.trimEnd());
  assert.deepEqual(counts, ['context-shared-prefix sealed_copies=1 prefix_bytes=32000'],
    'expected one sealed_copies witness for the shared 32000-byte prefix');
}
