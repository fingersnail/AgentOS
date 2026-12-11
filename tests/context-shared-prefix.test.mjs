import assert from 'node:assert/strict';
import { mkdtemp, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { runSequence } from './scenarios/context-shared-prefix.mjs';

test('shared prefix requires exactly one serial witness', async t => {
  const directory = await mkdtemp(join(tmpdir(), 'shared-prefix-'));
  t.after(() => rm(directory, { recursive: true, force: true }));
  async function run(lines) {
    const boot = async (name, run, { onUart }) => {
      const rows = [{ agents: 4, share: true, prefix_bytes: 32000 }];
      for (const depth of [1, 5, 20, 50]) {
        for (let owner = 0; owner < 4; owner++) rows.push({ depth, owner });
        rows.push({ depth, samples: 4, sleeping: 4 });
      }
      for (const chunk of lines) onUart(Buffer.from(chunk));
      return run({ expectLine: async () => rows.length
        ? 'context-scale ' + JSON.stringify(rows.shift()) : 'bench-context-scale: ok' });
    };
    return runSequence(boot, { directory });
  }
  const good = 'context-shared-prefix sealed_copies=1 prefix_bytes=32000\r\n';
  await run([good.slice(0, 19), good.slice(19)]);
  await assert.rejects(run([good, good]), /sealed_copies/);
  await assert.rejects(run([]), /sealed_copies/);
  await assert.rejects(run([good.replace('copies=1', 'copies=2')]), /sealed_copies/);
});
