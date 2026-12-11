import assert from 'node:assert/strict';

// Match both halves by call ID. An unrelated result, or the assistant merely
// describing a tool, must not advance the scripted provider.
export function toolResult(request, call) {
  const messages = request.messages;
  const calls = messages.flatMap((m, index) => m.role === 'assistant'
    ? (m.tool_calls ?? []).filter(c => c.id === call.id).map(c => ({ c, index })) : []);
  const results = messages.filter(m => m.role === 'tool' && m.tool_call_id === call.id);
  assert.equal(calls.length, 1, 'expected a single assistant call ' + call.id);
  assert.equal(results.length, 1, 'expected a single tool result ' + call.id);
  const { c, index } = calls[0];
  assert.equal(c.function.name, call.name, 'wrong tool for ' + call.id);
  assert.deepEqual(JSON.parse(c.function.arguments), JSON.parse(call.arguments), 'changed arguments for ' + call.id);
  assert(index < messages.indexOf(results[0]), 'result precedes call ' + call.id);
  assert.equal(typeof results[0].content, 'string');
  return results[0].content;
}
