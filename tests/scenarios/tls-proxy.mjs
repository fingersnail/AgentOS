import assert from 'node:assert/strict';
import { withGuestModel } from '../guest-model.mjs';
import { withProxy } from '../guest-tls.mjs';

export const optionalEntry = true;
export const paths = ['tools/tls-proxy.py', 'tools/tls_relay.py', 'tests/guest-tls.mjs'];

export async function runSequence(boot, context) {
  const script = [{ text: ['hello ', 'tls'], delay_ms: 45, usage: { prompt_tokens: 4, completion_tokens: 2 } }];
  await withGuestModel(script, (requests, port) => withProxy(context, port, async config => {
    await boot('tls-proxy', async guest => {
      await guest.expectLine('tls-proxy: status=200 deltas=2 total_tokens=6 done=true');
      await guest.expectLine(/^tls-proxy: handshake_ns=[1-9]\d* write_bytes=[1-9]\d* read_bytes=[1-9]\d*$/);
      await guest.expectLine('tls-proxy: ok');
    }, { config });
    assert.equal(requests.length, 1);
    assert.equal(requests[0].stream, true);
  }), { port: 0 });
}
