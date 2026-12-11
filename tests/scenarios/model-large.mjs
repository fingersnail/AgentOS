import assert from 'node:assert/strict';
import { writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { withGuestModel } from '../guest-model.mjs';
import { sha } from '../incremental-probes.mjs';

export const paths = ['components/model', 'components/net', 'tests/guest-probes/src/model_wire.rs'];
export const guestProbes = true, programFiles = true;
export const timeoutSeconds = 90, memoryMiB = 512;

function wire(prompt) {
  return Buffer.from(JSON.stringify({model:'mock', messages:[{role:'user', content:prompt}],
    stream:true, stream_options:{include_usage:true}}));
}

export async function runSequence(boot, {directory}) {
  const bytes = 512 * 1024;
  const count = bytes - wire('').length;
  const expected = wire('abcdefghijklmnopqrstuvwxyz'.repeat(Math.ceil(count / 26)).slice(0, count));
  assert.equal(expected.length, bytes);
  const sizeFile = join(directory, 'prompt-size');
  await writeFile(sizeFile, String(count));
  const received = [];
  await withGuestModel((body, raw) => {
    received.push({bytes:raw.length, sha256:sha(raw)});
    assert.equal(raw.length, bytes, 'HTTP body bytes');
    assert.equal(received.at(-1).sha256, sha(expected), 'complete HTTP body SHA-256');
    return {text:'received'};
  }, () => boot('test-model-large', async guest => {
    try {
      const line = await guest.expectLine(/^large ns [0-9]+$/);
      guest.observe(line);
      await guest.expectLine('test-model-large: ok');
      assert.equal(received.length, 1, 'one complete TCP request');
    } finally { guest.observe('provider ' + JSON.stringify(received)); }
  }, {files:{'prompt-size':sizeFile}}));
}
