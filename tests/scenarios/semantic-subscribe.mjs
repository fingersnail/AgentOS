import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import { withGuestModel } from '../guest-model.mjs';

export const guestProbes = true;
export const optionalEntry = true;

export async function runSequence(boot) {
  const fixture = new URL('../../agents/matcher/mock.json', import.meta.url);
  const script = JSON.parse(await readFile(fixture, 'utf8'));
  const revoked = Promise.withResolvers();
  let replies = 0;
  await withGuestModel(script, async requests => {
    await boot('semantic-subscribe', async guest => {
      const pattern = /^semantic-subscribe: round=(\d+) indexed=(\d+) conditions=(\d+) matched=(\d+) decided=(\d+) plain_wakes=(\d+) performance_wakes=(\d+) schema_wakes=(\d+) elapsed_ns=(\d+)$/;
      for (const expected of [
        [1, 3, 2, 0, 2, 1, 0, 0],
        [2, 3, 2, 0, 0, 1, 1, 1],
        [3, 3, 2, 1, 1, 1, 0, 1],
        [4, 3, 2, 0, 2, 1, 1, 1],
      ]) {
        if (expected[0] === 3) {
          await guest.expectLine('semantic-subscribe: claimed subscription revoked');
          revoked.resolve();
        }
        const [, ...fields] = pattern.exec(await guest.expectLine(pattern));
        assert(BigInt(fields.pop()) > 0n);
        assert.deepEqual(fields.map(Number), expected);
      }
      await guest.expectLine('semantic-subscribe: ok');
    }).finally(() => revoked.resolve());
    assert.equal(requests.length, 4, 'one decision request per batch');
    for (const { messages } of requests) {
      const prompt = messages.filter(m => m.role === 'user').map(m => m.content).join('\n');
      for (const condition of ['performance regression', 'database schema change']) assert(prompt.includes(condition));
      assert.match(prompt, /document\.changed/);
    }
  }, { beforeReply: () => ++replies === 3 ? revoked.promise : undefined });
}
