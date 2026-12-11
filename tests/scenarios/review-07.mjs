import assert from 'node:assert/strict';
import { randomUUID } from 'node:crypto';
import { withGuestModel } from '../guest-model.mjs';

export const network = true;
export const paths = ['agents/install', 'runtime/agent', 'runtime/harness', 'components/model'];

export async function runSequence(boot) {
  const prompts = ['first ' + randomUUID(), 'second ' + randomUUID()];
  const started = Promise.withResolvers();
  const seen = [];
  await withGuestModel(request => {
    const text = request.messages.filter(m => m.role === 'user').at(-1)?.content ?? '';
    const i = prompts.findIndex(p => text.includes(p));
    assert(i >= 0 && !seen.includes(i), 'unknown or duplicate model wake');
    seen.push(i);
    if (!i) started.resolve();
    return { text: 'reply ' + prompts[i], delay_ms: i === 0 ? 300 : 0 };
  }, async () => {
    await boot('web-model', async guest => {
      await guest.expectLine('webgw: ready');
      const socket = await guest.websocket('/ws/v1');
      const originals = new Map(), replies = new Map();
      try {
        while (JSON.parse(await socket.receive()).type !== 'ready') { /* initial history */ }
        const send = i => socket.send(JSON.stringify({ request: i + 1, command: { type: 'message', text: prompts[i] } }));
        send(0); await started.promise; send(1);
        while (replies.size < 2) {
          const m = JSON.parse(await socket.receive());
          assert.notEqual(m.type, 'error', m.reason);
          if (m.type === 'original') originals.set(m.message, m.text);
          if (m.type === 'projection' && m.kind === 'reply' && m.text.startsWith('reply ')) replies.set(m.message, m.text);
        }
      } finally { socket.close(); }
      for (const [id, answer] of replies) assert.equal(answer, 'reply ' + originals.get(id));
      assert.deepEqual([...originals.values()].sort(), [...prompts].sort());
      await guest.sendLine('quit');
      const rows = (await guest.serialMatching(/^m3 web-model \{/)).map(l => JSON.parse(l.slice('m3 web-model '.length)));
      const calls = rows.filter(r => r.kind === 'request');
      assert.equal(calls.length, 2);
      assert.equal(new Set(calls.map(r => r.agent)).size, 1);
      assert.equal(new Set(calls.map(r => r.activity)).size, 2);
    });
    assert.deepEqual(seen, [0, 1]);
  });
}
