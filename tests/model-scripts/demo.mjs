import assert from 'node:assert/strict';
import { toolResult } from '../model-turn.mjs';
import { fixedAssignment } from './assignment.mjs';
import { objectId } from '../object-id.mjs';

export const csv = 'category,value\nA,2\nB,6\nA,4';
export const prompt = '把这组数据按类别统计平均值，画成柱状图\n' + csv;
export const clickReply = 'A 类平均值为 3。';
export const groups = ['A', 'B'];

export function averages(data) {
  const [, ...rows] = data.trim().split('\n');
  const sums = new Map();
  for (const row of rows) {
    const [category, value] = row.split(',');
    const [sum, count] = sums.get(category) ?? [0, 0];
    sums.set(category, [sum + Number(value), count + 1]);
  }
  return Object.fromEntries([...sums].map(([key, [sum, count]]) => [key, sum / count]));
}

// The guest reads the actual CSV bytes. Each row has a one-character category
// and a one-digit value. Leave seven bytes of padding for the last 64-bit load.
function parser(data) {
  const lines = ['.entry parse', '.exit statistics', 'parse:'];
  let offset = data.indexOf('\n') + 1;
  for (const [i, row] of data.slice(offset).split('\n').entries()) {
    lines.push('mov r10, 255', 'mov r8, [csv+' + offset + ']', 'and r8, r10',
      'mov r9, [csv+' + (offset + 2) + ']', 'and r9, r10', 'mov r10, 48', 'sub r9, r10',
      'mov r10, 65', 'cmp r8, r10', 'je a' + i, 'mov r10, 16', 'jmp add' + i,
      'a' + i + ':', 'mov r10, 0', 'add' + i + ':', 'mov r8, [work+r10]', 'add r8, r9',
      'mov [work+r10], r8', 'mov r11, 8', 'add r10, r11', 'mov r8, [work+r10]',
      'mov r11, 1', 'add r8, r11', 'mov [work+r10], r8');
    offset += row.length + 1;
  }
  return [...lines, 'exit statistics'].join('\n') + '\n';
}

const statistic = ['.entry means', 'means:', 'mov r8, [work+0]', 'mov r9, [work+8]',
  'div r8, r9', 'mov [means+0], r8', 'mov r8, [work+16]', 'mov r9, [work+24]',
  'div r8, r9', 'mov [means+8], r8', 'ret'].join('\n') + '\n';

function chart(values) {
  const bars = groups.map(k => `<button data-category="${k}" data-mean="${values[k]}" style="height:${values[k] * 22}px">${k} · ${values[k]}</button>`);
  return '<!doctype html><meta charset="utf-8"><title>分类平均值</title><h1>分类平均值</h1>' +
    '<div style="display:flex;gap:20px;align-items:end">' + bars.join('') + '</div>' +
    '<script src="/display-bridge.js"></script><script>document.addEventListener("click",e=>{' +
    'const b=e.target.closest("[data-category]");if(b)AgentDisplay.interact("pick",{category:b.dataset.category})})</script>';
}

function bytes(value, length) {
  assert(Array.isArray(value) && value.length === length && value.every(b => Number.isInteger(b) && b >= 0 && b <= 255),
    'expected ' + length + ' bytes from guest');
  return value;
}

const toolNames = request => new Set((request.tools ?? []).map(t => t.function.name));
const userText = request => request.messages.filter(m => m.role === 'user').map(m => m.content).join('\n');

export default function demoScript(observe = () => {}, {environment = 'general'} = {}) {
  const state = {};
  const region = length => JSON.stringify({ kind: 'new_region', length });
  let round = 0, previous, yielded = false;
  const steps = [
    ['env.create', () => []],
    ['env.declare', ([env]) => { assert.match(env, /^environment_[a-f0-9]{32}$/); state.env = env; return [env, 'csv', 'region', '']; }],
    ['env.bind', () => [state.env, 'csv', region(Buffer.byteLength(csv) + 7)]],
    ['env.region.write', () => [state.env, 'csv', 0, [...Buffer.from(csv)]]],
    ['env.declare', () => [state.env, 'work', 'region', '']],
    ['env.bind', () => [state.env, 'work', region(32)]],
    ['env.declare', () => [state.env, 'means', 'region', '']],
    ['stream.submit', () => [state.env, parser(csv)]],
    ['stream.create', ([hash]) => { state.entry = bytes(hash, 32); return [hash, state.env]; }],
    ['stream.start', ([flow]) => { assert.match(flow, objectId); state.flow = flow; return [flow, state.env]; }],
    ['stream.submit', ([activity]) => { assert.match(activity, /^activity_[a-f0-9]{32}$/); state.activity = activity; return [state.env, statistic]; }],
    ['stream.edit', ([hash]) => [state.flow, state.entry, 0, 'append', bytes(hash, 32)]],
    ['env.bind', () => [state.env, 'means', region(16)]],
    ['env.region.read', () => [state.env, 'means', 0, 16]],
    ['display.publish', ([data]) => {
      const result = Buffer.from(bytes(data, 16));
      const values = Object.fromEntries(groups.map((k, i) => [k, Number(result.readBigUInt64LE(i * 8))]));
      assert.deepEqual(values, averages(csv), 'guest statistics must agree with the CSV');
      state.values = values;
      return [state.env, '分类平均值', chart(values)];
    }],
  ];
  return request => {
    const system = request.messages.filter(m => m.role === 'system').map(m => m.content).join('\n');
    const input = userText(request);
    const role = /路由|router|管家|steward|承接|统计员|statistics worker|门面|facade/i.exec(system)?.[0];
    if (role && /路由|router|管家|steward/i.test(role)) {
      const coordinator = /路由|router/i.test(role) ? 'router' : 'steward';
      observe('model', coordinator);
      assert(input.includes('按类别') || input.includes('statistics'), 'coordinator did not see the original task');
      const decision = fixedAssignment(request, coordinator, {environment}, recipient => {
        state.recipient = recipient;
        observe('route', recipient);
      });
      return {text:JSON.stringify(decision)};
    }
    const tools = toolNames(request);
    assert((!role || /承接|统计员|statistics worker/i.test(role)) && tools.has('stream.submit'),
      'unrecognized mock role: role=' + (role ?? '(absent)') + ' tools=' + [...tools].join(','));
    observe('model', 'worker');
    assert(state.recipient, 'worker ran before routing');
    if (round === 0) assert(input.includes(csv), 'worker did not receive the original CSV');
    if (round > steps.length) {
      assert(!state.clicked, 'duplicate post-click response');
      assert(input.includes(state.display) && /pick/.test(input) && /["\\ ]A["\\ ]|类别.{0,12}A/.test(input),
        'worker must see the selected version and A click');
      state.clicked = true;
      observe('interaction', state.display);
      return { text: clickReply };
    }
    const result = previous ? JSON.parse(toolResult(request, previous)) : [];
    assert(Array.isArray(result), 'worker tool failed: ' + previous?.name);
    if (previous?.name === 'stream.start' || previous?.name === 'stream.edit') {
      const code = previous.name === 'stream.start';
      const event = input.split('\n').find(line => line.includes(state.flow) && line.includes(state.env) &&
        (code ? /出口.{0,60}开放|代码缺失|code.miss/i.test(line) : /means/.test(line) && /缺失|开放|missing/i.test(line)));
      if (!event) {
        assert(!yielded, 'next wake did not contain the required miss summary');
        yielded = true;
        return { text: '正在处理数据，等待程序流事件。' };
      }
      yielded = false;
      observe(code ? 'code-miss' : 'binding-miss', state.flow);
    }
    if (round === steps.length) {
      const [published] = result;
      state.display = typeof published === 'string' ? published : published?.id;
      assert.match(state.display, /^display_[a-f0-9]{32}$/);
      round++;
      observe('publish', state.display);
      return { text: ['已完成统计，', '请查看分类平均值柱状图。'], delay_ms: 30 };
    }
    const [name, argumentsFor] = steps[round++];
    const args = argumentsFor(result);
    const schema = request.tools?.find(t => t.function.name === name)?.function.parameters;
    assert(schema, 'worker tool missing: ' + name);
    const keys = schema.required ?? [];
    assert.equal(keys.length, args.length, 'worker tool signature: ' + name);
    previous = { id: 'demo_' + round, name, arguments: JSON.stringify(Object.fromEntries(keys.map((k, i) => [k, args[i]]))) };
    observe('tool', name);
    return { tool_calls: [previous] };
  };
}
