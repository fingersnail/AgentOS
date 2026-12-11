import assert from 'node:assert/strict';
import { withGuestModel } from '../guest-model.mjs';
export const legacyGuestForward = true;

export async function runSequence(boot) {
  await withGuestModel([{ text: 'ok' }], async requests => {
    await boot('tcp-client', async guest => {
      await guest.expectLine('tcp-client: 10.0.2.2:18081 HTTP/1.1 200 OK');
      await guest.expectLine('tcp-client: ok');
    });
    assert.equal(requests.length, 1);
    assert.equal(requests[0].stream, true);
    assert.deepEqual(requests[0].messages, [{ role: 'user', content: 'tcp' }]);
  });
}
