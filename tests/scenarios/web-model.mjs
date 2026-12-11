import assert from 'node:assert/strict';
import { randomUUID } from 'node:crypto';
import { withGuestModel } from '../guest-model.mjs';
import webModelScript, { reply } from '../model-scripts/web-model.mjs';

export const optionalEntry = true;
export const network = true;
export const paths = ['tests/model-turn.mjs', 'components/env', 'tests/model-scripts/web-model.mjs'];

export async function browserReply(socket, prompt) {
  const update = async () => {
    const msg = JSON.parse(await socket.receive());
    assert.notEqual(msg.type, 'error', msg.reason);
    return msg;
  };
  while ((await update()).type !== 'ready') { /* consume initial history */ }
  socket.send(JSON.stringify({ request: 1, command: { type: 'message', text: prompt } }));
  let message;
  let acknowledged = false;
  let complete = false;
  const progress = [];
  while (!acknowledged || !complete) {
    const m = await update();
    if (m.type === 'result' && m.request === 1) {
      assert.deepEqual(m.values, []);
      acknowledged = true;
    }
    if (m.type === 'original' && m.text === prompt) {
      assert.match(m.message, /^message_[a-f0-9]{32}$/);
      message = m.message;
    }
    if (m.type !== 'projection' || !message || m.message !== message) continue;
    if (m.kind === 'progress' && m.text && m.text !== reply.join('') && reply.join('').startsWith(m.text)) {
      progress.push(m.output);
    }
    if (m.kind === 'reply' && m.text === reply.join('')) {
      assert(progress.some(p => p.id === m.output.id && BigInt(p.version) < BigInt(m.output.version)),
        'expected an earlier partial version of the same output for this original');
      complete = true;
    }
  }
}

export async function runSequence(boot) {
  const prompt = '请计算程序流的结果 ' + randomUUID();
  const script = webModelScript(prompt);
  await withGuestModel(script, async requests => {
    const trace = await boot('web-model', async guest => {
      await guest.expectLine('webgw: ready');
      const socket = await guest.websocket('/ws/v1');
      try { await browserReply(socket, prompt); }
      finally { socket.close(); }
      await guest.sendLine('quit');
      const lines = await guest.serialMatching(/^(?:m3 web-model \{|web-model: ok$)/);
      assert.equal(lines.pop(), 'web-model: ok');
      return lines.map(l => JSON.parse(l.slice('m3 web-model '.length)));
    });
    const calls = trace.filter(r => r.kind === 'tool');
    assert.deepEqual(calls.map(c => c.tool_call_id), [
      'new_env', 'open_answer', 'entry', 'flow', 'start', 'continuation', 'fill_edge', 'fill_answer', 'read_answer',
    ]);
    const usage = trace.filter(r => r.kind === 'usage');
    assert.equal(usage.length, 1);
    assert(calls.every(r => r.agent === usage[0].agent));
    assert.deepEqual([usage[0].input_tokens, usage[0].output_tokens], [12, 2]);
    assert.equal(trace.filter(r => r.kind === 'request').length, requests.length);
  });
}
