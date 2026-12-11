import assert from 'node:assert/strict';
import { withGuestModel } from '../guest-model.mjs';
import { checkRetryRequests, expectRetry, retryScript } from '../model-retry.mjs';

export const paths = ['tests/model-retry.mjs'];

export async function runSequence(boot) {
  const script = await retryScript();
  await withGuestModel(script, async requests => {
    await boot('model-io', async guest => {
      await expectRetry(guest, 'model-io', script);
      await guest.expectLine('model-io: ok');
    });
    checkRetryRequests(requests);
    assert.equal(requests[0].model, 'mock');
    assert.deepEqual(requests[0].messages, [
      { role: 'system', content: '固定前缀' }, { role: 'user', content: '回答测试问题' },
    ]);
  });
}
