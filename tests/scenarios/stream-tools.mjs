import assert from 'node:assert/strict';
import { objectIdText } from '../object-id.mjs';

export const optionalEntry = true;

export function checkTools(lines) {
  const calls = [], measures = [], summaries = [];
  let result;
  for (const [index, line] of lines.entries()) {
    if (line.startsWith('stream-tools call ')) {
      const call = /^stream-tools call ([\w.]+) agent=(\S+) activity=(\S+) args=(\[.*\])$/.exec(line);
      assert(call, 'invalid call record: ' + line);
      const [, name, agent, activity, args] = call;
      calls.push({ index, name, agent, activity, args });
    } else if (line.startsWith('stream-tools measure ')) {
      const m = /^stream-tools measure name=([\w.]+) agent=(\S+) activity=(\S+) elapsed_ns=(\d+)$/.exec(line);
      assert(m, 'invalid measurement: ' + line);
      measures.push(m.slice(1, 4).join(' '));
    } else if (line.startsWith('stream-tools summary ')) {
      const [, kind, text] = /^stream-tools summary ([\w.]+) (.+)$/.exec(line) ?? [];
      assert(text, 'empty event summary');
      summaries.push({ kind, text, index });
    } else if (line.startsWith('stream-tools result ')) {
      assert.equal(result, undefined, 'unexpected second result');
      assert.equal(line, 'stream-tools result prefix_executions=1 answer=42');
      result = index;
    }
  }
  assert.deepEqual(summaries.map(s => s.kind), ['stream.code_missing', 'environment.missing']);
  const [code, binding] = summaries;
  assert.match(code.text, /出口|exit/i);
  assert.match(code.text, /stream\.edit/);
  assert.match(binding.text, /double/);
  assert.match(binding.text, /\b21\b/);
  assert.match(binding.text, /env\.bind/);
  const location = new RegExp(`流 (${objectIdText.source})，活动 (${objectIdText.source})，环境 (${objectIdText.source})(?![\\w-])`);
  const original = location.exec(code.text);
  const resumed = location.exec(binding.text);
  assert(original && resumed, 'missing flow, activity or environment in event summary');
  assert.deepEqual(resumed.slice(1), original.slice(1), 'binding miss belongs to a different execution');

  // Use the published order within each phase. Setup and inspection calls may
  // be interleaved. The fill must follow the corresponding event.
  function phase(start, end, required) {
    let cursor = start;
    for (const [name, arg] of required) {
      const c = calls.find(c => c.index > cursor && c.index < end && c.name === name && (!arg || c.args.includes(arg)));
      assert(c, 'missing ordered ' + name + (arg ? ' for ' + arg : ''));
      cursor = c.index;
    }
  }
  assert(result > binding.index, 'missing result readback after the binding miss');
  phase(-1, code.index, [['env.list'], ['stream.create'], ['stream.submit'], ['stream.start']]);
  phase(code.index, binding.index, [['stream.describe'], ['stream.edit', 'append']]);
  phase(binding.index, result, [['stream.describe'], ['stream.submit'], ['stream.create'], ['env.bind', 'double'], ['env.region.read', 'result']]);
  assert.deepEqual(measures.sort(), calls.map(c => [c.name, c.agent, c.activity].join(' ')).sort(),
    'each named call must have a measurement attributed to its caller');
}

export async function run(guest) {
  const lines = await guest.serialMatching(/^stream-tools(?: |:)/);
  assert.equal(lines.pop(), 'stream-tools: ok');
  checkTools(lines);
}
