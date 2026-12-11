import assert from 'node:assert/strict';
import { randomUUID } from 'node:crypto';
import { withGuestModel } from '../guest-model.mjs';
export const guestProbes = true;
export const paths = ['tests/guest-probes/src/http.rs'];
export const legacyGuestForward = true;

export async function runSequence(boot) {
  const parts = ['第一段 ' + randomUUID(), ' 第二段 ' + randomUUID()];
  const usage = { prompt_tokens: 12, completion_tokens: 5 };
  await withGuestModel([{ text: parts, delay_ms: 20, usage }], async requests => {
    await boot('net-model-http', async guest => {
      const deltas = [];
      const finishes = [];
      const usages = [];
      for (;;) {
        const payload = (await guest.expectLine(/^data: /)).slice(6);
        if (payload === '[DONE]') break;
        const chunk = JSON.parse(payload);
        for (const choice of chunk.choices) {
          if (choice.delta.content) {
            assert.equal(finishes.length, 0, 'text arrived after completion');
            deltas.push(choice.delta.content);
          }
          if (choice.finish_reason) finishes.push(choice.finish_reason);
        }
        if (chunk.usage) {
          assert.deepEqual(finishes, ['stop']);
          usages.push(chunk.usage);
        }
      }
      assert.deepEqual(deltas, parts);
      assert.deepEqual(finishes, ['stop']);
      assert.deepEqual(usages, [{ ...usage, total_tokens: 17 }]);
      await guest.expectLine('net-model-http: ok');
    });
    assert.equal(requests.length, 1);
    assert.equal(requests[0].stream, true);
    assert.equal(requests[0].stream_options.include_usage, true);
    assert(requests[0].messages.some(m => m.role === 'user'));
  });
}
