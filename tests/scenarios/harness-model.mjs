import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import { withGuestModel } from '../guest-model.mjs';
import { toolResult } from '../model-turn.mjs';

export const optionalEntry = true;
export const paths = ['tests/model-turn.mjs', 'agents/install', 'tests/host/harness/fixtures/tool-rounds.json'];
const fixture = new URL('../host/harness/fixtures/tool-rounds.json', import.meta.url);

export async function runSequence(boot) {
  const script = JSON.parse(await readFile(fixture, 'utf8'));
  await withGuestModel(script, async requests => {
    const records = await boot('harness-model', async guest => {
      const lines = await guest.serialMatching(/^(?:m3 harness-model \{|harness-model: ok$)/);
      assert.equal(lines.pop(), 'harness-model: ok');
      return lines.map(l => JSON.parse(l.slice('m3 harness-model '.length)));
    });
    assert.equal(requests.length, script.length);
    const calls = records.filter(r => r.kind === 'tool');
    const results = records.filter(r => r.kind === 'tool_result');
    assert.deepEqual(results.map(r => r.success), [true, false, true]);
    assert.deepEqual(records.filter(r => r.kind === 'reply').map(r => r.text),
      script.filter(step => step.text).map(step => step.text.join('')));
    assert.equal(calls.length, results.length);
    assert.equal(records.filter(r => r.kind === 'request').length, requests.length);
    let next = 0;
    for (const [round, step] of script.entries()) {
      if (!step.tool_calls) continue;
      const [call] = step.tool_calls;
      const observed = calls[next];
      const result = results[next++];
      assert(requests[round].tools.some(t => t.function.name === call.name));
      assert.deepEqual([observed.tool_call_id, observed.name], [call.id, call.name]);
      assert.equal(result.tool_call_id, call.id);
      assert.equal(observed.activity, result.activity);
      assert(records.indexOf(observed) < records.indexOf(result));
      assert.equal(toolResult(requests[round + 1], call), result.text);
      if (!result.success) assert.match(result.text, /error|fail|错误/i);
    }
  });
}
