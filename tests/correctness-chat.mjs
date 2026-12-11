import assert from 'node:assert/strict';
import { withGuestModel } from './guest-model.mjs';
import { fixedAssignment } from './model-scripts/assignment.mjs';
import { toolResult } from './model-turn.mjs';

export function respondWith(recipe, prefix = 'check_', observe = () => {}) {
  let call, answer, expectedError, sequence = 0;
  return request => {
    if (answer !== undefined) return { text: answer };
    let result;
    if (call) {
      const content = toolResult(request, call);
      const active = call.name === 'stream.frame.read' &&
        ['tool error: Failed("Running")', 'tool error: Failed("UnknownObject")'].includes(content);
      if (expectedError !== undefined) {
        assert.equal(content, expectedError, call.name + ' expected error');
        result = content;
      } else {
        assert(active || !content.startsWith('tool error:'), call.name + ' returned ' + content);
        result = active ? [null] : JSON.parse(content);
      }
      observe(call.name, result);
    }
    const step = recipe.next(result);
    if (step.done) { answer = step.value; return { text: answer }; }
    const [name, values, error] = step.value;
    expectedError = error;
    const schema = request.tools.find(t => t.function.name === name)?.function.parameters;
    assert(schema, 'missing guest tool ' + name);
    const keys = schema.required ?? [];
    assert.equal(keys.length, values.length, 'unexpected signature for ' + name);
    call = { id: prefix + (++sequence), name,
      arguments: JSON.stringify(Object.fromEntries(keys.map((key, i) => [key, values[i]]))) };
    return { tool_calls: [call] };
  };
}

export async function chatBoot(boot, prompt, worker, drive, delivery = {environment:'program'}) {
  const provider = request => {
    const system = request.messages.find(m => m.role === 'system')?.content ?? '';
    const role = system.includes('你是管家') ? 'steward' : system.includes('你是路由') ? 'router' : 'worker';
    return role === 'worker' ? worker(request) : {text:JSON.stringify(fixedAssignment(request, role, delivery))};
  };
  return withGuestModel(provider, () => boot('m4-demo', async guest => {
    await guest.expectLine('webgw: ready');
    const socket = await guest.websocket('/ws/v1');
    const receive = async () => {
      const row = JSON.parse(await socket.receive());
      assert.notEqual(row.type, 'error', row.reason);
      return row;
    };
    try {
      while ((await receive()).type !== 'ready') { /* consume the saved conversation */ }
      socket.send(JSON.stringify({request: 1, command: {type: 'message', text: prompt}}));
      let row;
      do { row = await receive(); } while (row.type !== 'original' || row.text !== prompt);
      assert.match(row.message, /^message_[a-f0-9]{32}$/);
      await drive({socket, receive, guest, message: row.message});
      await guest.sendLine('quit');
      await guest.expectLine('m4-demo: ok');
    } finally { socket.close(); }
  }));
}
