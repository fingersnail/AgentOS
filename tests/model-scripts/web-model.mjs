import assert from 'node:assert/strict';
import { toolResult } from '../model-turn.mjs';
import { objectId } from '../object-id.mjs';

const first = '.entry first\n.exit more\nfirst:\n mov r8, 40\n mov r9, 1\n exit more\n';
const next = '.entry store\nstore:\n add r8, r9\n mov [answer+0], r8\n mov r10, [answer+0]\n mov [answer+8], r10\n ret\n';
export const reply = ['恢复后的结果为', ' 41。'];

function object(value) {
  assert.match(value, objectId);
  return value;
}

function bytes(value, size) {
  assert(Array.isArray(value) && value.length === size && value.every(b => Number.isInteger(b) && b >= 0 && b <= 255),
    'expected ' + size + ' result bytes');
  return value;
}

function eventSummary(request, kind, state) {
  const code = kind === 'code';
  const marker = code ? /代码缺失|开放出口|出口.{0,48}开放|code[ ._-]*(?:miss|gap)|open (?:edge|exit)/i
    : /环境缺失|绑定缺失|开放(?:项|区域)|(?:binding|environment|env)[ ._-]*(?:miss|gap)|open (?:slot|region|binding)/i;
  const userLines = request.messages.filter(m => m.role === 'user').flatMap(m => m.content.split('\n'));
  const owner = code ? state.flow : state.env;
  const matches = userLines.filter(line => marker.test(line) && line.includes(owner) && (code || line.includes('answer')));
  if (!matches.length) return false;
  assert.equal(matches.length, 1, 'duplicate ' + kind + ' miss for ' + owner);
  assert.match(matches[0], code ? /出口|\bexit\b|\bedge\b/i : /区域|region|写|write/i);
  return true;
}

// A new provider instance for each conversation. IDs, fragment hashes and the
// published region contents all come back across the wire from this guest.
export default function webModelScript(prompt = '') {
  const state = {};
  let previous;
  function round(id, name, args) {
    return request => {
      assert.equal(request.stream, true);
      let result;
      if (previous) {
        result = JSON.parse(toolResult(request, previous));
        assert(Array.isArray(result), 'tool must have succeeded: ' + previous.name);
      } else {
        assert(request.messages.some(m => m.role === 'user' && m.content?.trim() && m.content.includes(prompt)), 'missing browser input');
      }
      const values = args(result, request);
      const tool = request.tools.find(t => t.function.name === name);
      assert(tool, 'tool not offered: ' + name);
      const parameters = tool.function.parameters.required ?? [];
      assert.equal(parameters.length, values.length, 'signature of ' + name);
      const named = Object.fromEntries(parameters.map((key, index) => [key, values[index]]));
      previous = { id, name, arguments: JSON.stringify(named) };
      return { tool_calls: [previous] };
    };
  }
  const rounds = [
    round('new_env', 'env.create', () => []),
    round('open_answer', 'env.declare', ([env]) => {
      state.env = object(env);
      return [env, 'answer', 'region', ''];
    }),
    round('entry', 'stream.submit', ([slot]) => {
      assert(Number.isSafeInteger(slot) && slot >= 0);
      return [state.env, first];
    }),
    round('flow', 'stream.create', ([hash]) => {
      state.entry = bytes(hash, 32);
      return [hash, state.env];
    }),
    round('start', 'stream.start', ([flow]) => {
      state.flow = object(flow);
      return [flow, state.env];
    }),
    round('continuation', 'stream.submit', ([activity]) => {
      object(activity);
      return [state.env, next];
    }),
    round('fill_edge', 'stream.edit', ([hash]) => [state.flow, state.entry, 0, 'append', bytes(hash, 32)]),
    round('fill_answer', 'env.bind', result => {
      assert.deepEqual(result, []);
      return [state.env, 'answer', JSON.stringify({ kind: 'new_region', length: 16 })];
    }),
    round('read_answer', 'env.region.read', result => {
      assert.deepEqual(result, []);
      return [state.env, 'answer', 0, 16];
    }),
    request => {
      const [raw] = JSON.parse(toolResult(request, previous));
      const answer = Buffer.from(bytes(raw, 16));
      assert.equal(answer.readBigUInt64LE(0), 41n, 'add must execute once');
      assert.equal(answer.readBigUInt64LE(8), 41n, 'load must observe the retried store');
      return { text: reply, delay_ms: 90, usage: { prompt_tokens: 12, completion_tokens: 2 } };
    },
  ];
  let turn = 0;
  let yielded = false;
  return request => {
    assert(turn < rounds.length, 'request after final answer');
    // A miss may arrive in this round or start a fresh wake after the current
    // Harness activity finishes. In both cases demand the actual event before repair.
    const after = previous?.id;
    if (after === 'start' || after === 'fill_edge') {
      const code = after === 'start';
      const kind = code ? 'code' : 'environment';
      if (!eventSummary(request, kind, state)) {
        toolResult(request, previous);
        assert(!yielded, 'next wake is missing the ' + kind + ' event summary');
        yielded = true;
        return { text: code ? '等待程序流到达出口。' : '等待区域写入。' };
      }
    }
    yielded = false;
    return rounds[turn++](request);
  };
}
