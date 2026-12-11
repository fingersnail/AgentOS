import assert from 'node:assert/strict';
import { withGuestModel } from '../guest-model.mjs';

export const guestProbes = true;
export const optionalEntry = true;

export async function runSequence(boot) {
  const summary = 'Seven samples passed.';
  await withGuestModel([{ text: summary }], async requests => {
    await boot('context-organize', async guest => {
      const pattern = /^context-organize: segments=(\d+)->(\d+) bytes=(\d+)->(\d+) elapsed_ns=(\d+) stable_prefix=(\d+) originals=(\d+) user=readable summary=(.+)$/;
      const [, before, after, bytes, compressed, elapsed, prefix, originals, text] =
        pattern.exec(await guest.expectLine(pattern));
      assert(Number(after) < Number(before) && Number(compressed) < Number(bytes), 'history did not shrink');
      assert(BigInt(elapsed) > 0n);
      assert.equal(Number(prefix), 2, 'system and original user message form the stable prefix');
      assert.equal(Number(originals), Number(before) - Number(after) + 1);
      assert.equal(text, summary);
      await guest.expectLine('context-organize: ok');
    });
    assert.equal(requests.length, 1);
    assert.match(JSON.stringify(requests[0].messages), /seven samples/i);
  });
}
