import assert from 'node:assert/strict';
import { isDeepStrictEqual } from 'node:util';
import { withGuestModel } from '../guest-model.mjs';
import { withProxy } from '../guest-tls.mjs';
import { checkRetryRequests, expectCompletion, expectRetry } from '../model-retry.mjs';
import httpsRetryScript from '../model-scripts/https-retry.mjs';

export const optionalEntry = true;
export const paths = ['tools/tls-proxy.py', 'tools/tls_relay.py', 'tests/guest-tls.mjs', 'tests/model-retry.mjs',
  'tests/model-scripts/https-retry.mjs'];

export async function runSequence(boot, context) {
  const script = await httpsRetryScript();
  await withGuestModel(script, (requests, port) => withProxy(context, port, async config => {
    await boot('model-https', async guest => {
      await expectCompletion(guest, 'model-https', script[0]);
      await expectRetry(guest, 'model-https', script.slice(1));
      await guest.expectLine('model-https: ok');
    }, { config });
    assert.equal(requests.length, 4);
    assert(!isDeepStrictEqual(requests[0].messages, requests[1].messages), 'control and retry should be different prompts');
    checkRetryRequests(requests.slice(1));
  }), { port: 0 });
}
