import assert from 'node:assert/strict';
import { withGuestModel } from '../guest-model.mjs';
import { historyBodies, sha } from '../incremental-probes.mjs';
export const guestProbes = true;
export const paths = ['components/model', 'components/context', 'tests/guest-probes/src/model_wire.rs', 'tests/mock-model.mjs'];

export async function runSequence(boot) {
  const seen = [];
  await withGuestModel((body, raw) => {
    const turn = seen.length;
    seen.push(sha(raw));
    return {text: 'answer ' + turn};
  }, async () => {
    await boot('test-model-history', async guest => {
      const first = (await guest.expectLine(/^first seal /)).split(' ').at(-1);
      await guest.expectLine('test-model-history: ok');
      assert.deepEqual(seen, historyBodies(first, 4).map(sha), 'wire SHA-256 by full-history encoding');
      guest.observe('raw request SHA-256 ' + seen.join(' '));
    });
  });
}
