import assert from 'node:assert/strict';
import test from 'node:test';
import webModelScript, { reply } from './model-scripts/web-model.mjs';
import { browserReply } from './scenarios/web-model.mjs';
import { checkRetryRequests } from './model-retry.mjs';
import { checkOrder } from './scenarios/sched-policy.mjs';
import { checkTools } from './scenarios/stream-tools.mjs';

const env = 'environment_' + '1'.repeat(32);
const flow = 'flow_' + '2'.repeat(32);
const activity = 'activity_' + '3'.repeat(32);
const prompt = '测试请求';
const signatures = {
  'env.create': [], 'env.declare': ['env', 'name', 'kind', 'path'], 'stream.submit': ['env', 'text'],
  'stream.create': ['entry', 'env'], 'stream.start': ['flow', 'env'],
  'stream.edit': ['flow', 'fragment', 'exit', 'operation', 'target'], 'env.bind': ['env', 'name', 'target'],
  'env.region.read': ['environment', 'name', 'offset', 'length'],
};

function replay({ separate = false, missingEvent, incorrectId, stored = 41 } = {}) {
  const provide = webModelScript(prompt);
  const messages = [{ role: 'user', content: prompt }];
  const tools = Object.entries(signatures).map(([name, required]) => ({ function: { name, parameters: { required } } }));
  const request = { messages, tools, stream: true };
  const answer = Buffer.alloc(16);
  answer.writeBigUInt64LE(41n);
  answer.writeBigUInt64LE(BigInt(stored), 8);
  const returns = [[env], [0], [Array(32).fill(17)], [flow], [activity], [Array(32).fill(18)], [], [], [[...answer]]];
  const order = [];
  for (const values of returns) {
    const step = provide(request);
    const [call] = step.tool_calls;
    order.push(call.name);
    messages.push({ role: 'assistant', tool_calls: [
      { id: call.id, function: { name: call.name, arguments: call.arguments } },
    ] });
    messages.push({ role: 'tool', tool_call_id: incorrectId === call.id ? 'other' : call.id, content: JSON.stringify(values) });
    if (call.id === 'start' || call.id === 'fill_edge') {
      if (separate || missingEvent === call.id) messages.push({ role: 'assistant', content: provide(request).text });
      if (missingEvent !== call.id) messages.push({ role: 'user', content: call.id === 'start'
        ? '流 ' + flow + ' 的出口 0（more）开放，可调用 stream.edit'
        : '环境 ' + env + ' 需要开放区域 "answer"，从字节偏移 0 写入 8 字节，可用 env.bind 填补' });
    }
  }
  assert.deepEqual(provide(request).text, reply);
  assert.deepEqual(order, ['env.create', 'env.declare', 'stream.submit', 'stream.create', 'stream.start',
    'stream.submit', 'stream.edit', 'env.bind', 'env.region.read']);
  assert.throws(() => provide(request), /after final/);
}

test('provider can repair on the same wake or on a new wake using returned IDs and hashes', () => {
  replay();
  replay({ separate: true });
});
test('provider withholds the final text on wrong linkage, missing event or skipped store', () => {
  assert.throws(() => replay({ incorrectId: 'entry' }), /single tool result/);
  for (const missingEvent of ['start', 'fill_edge']) assert.throws(() => replay({ missingEvent }), /missing the .* event/);
  assert.throws(() => replay({ stored: 0 }), /retried store/);
});

test('browser must receive a partial version of the same output under its own original message', async () => {
  const message = 'message_' + 'c'.repeat(32);
  async function exchange(priorId) {
    const updates = [
      { type: 'ready' }, { type: 'result', request: 1, values: [] }, { type: 'original', message, text: prompt },
      { type: 'projection', kind: 'progress', message, text: reply[0], output: { id: priorId, version: '2' } },
      { type: 'projection', kind: 'reply', message, text: reply.join(''), output: { id: 'answer', version: '3' } },
    ];
    await browserReply({ receive: () => JSON.stringify(updates.shift()), send(data) {
      assert.deepEqual(JSON.parse(data), { request: 1, command: { type: 'message', text: prompt } });
    } }, prompt);
  }
  await exchange('answer');
  await assert.rejects(exchange('unrelated'), /partial version/);
});

test('retry evidence rejects an extra request and a retry that includes partial text', () => {
  const request = { stream: true, stream_options: { include_usage: true }, prompt_cache_key: 'prefix',
    messages: [{ role: 'user', content: 'go' }] };
  checkRetryRequests([request, request, structuredClone(request)]);
  assert.throws(() => checkRetryRequests(Array(4).fill(request)), /completed attempt/);
  assert.throws(() => checkRetryRequests([request, request, { ...request, messages: [] }]), /interrupted output/);
});

test('compare chain completion ranks across both modes independently of elapsed time', () => {
  const others = Array.from({ length: 8 }, (_, i) => 'I' + i);
  const chain = ['root', 'middle', 'tail'];
  const trial = (mode, names) => {
    const order = names.map((name, i) => name + '@' + i % 4);
    const hints = mode === 'fifo' ? [] : ['root:2@0', 'I0:0@0'];
    return `sched-policy: mode=${mode} hints=${JSON.stringify(hints)} order=${JSON.stringify(order)} elapsed_ns=20`;
  };
  const fifo = trial('fifo', [...others, ...chain]);
  checkOrder([fifo, trial('policy', [...chain, ...others])]);
  assert.throws(() => checkOrder([fifo, trial('policy', ['root', ...others, 'middle', 'tail'])]), /earlier/);
  assert.throws(() => checkOrder([fifo]), /both FIFO and policy/);
});

test('stream tools evidence ties both miss summaries and every measured call to the execution', () => {
  const location = '流 ' + flow + '，活动 ' + activity + '，环境 ' + env;
  const code = 'stream-tools summary stream.code_missing ' + location + ' 的出口 0 需要 stream.edit';
  const binding = 'stream-tools summary environment.missing ' + location + ' 缺少 double(21)，用 env.bind';
  const lines = [];
  const measurements = [];
  const call = (name, args = '[]') => {
    lines.push(`stream-tools call ${name} agent=a activity=b args=${args}`);
    measurements.push(`stream-tools measure name=${name} agent=a activity=b elapsed_ns=10`);
  };
  for (const name of ['env.list', 'stream.create', 'stream.submit', 'stream.start']) call(name);
  lines.push(code);
  call('stream.describe');
  call('stream.edit', '[append]');
  lines.push(binding);
  for (const name of ['stream.describe', 'stream.submit', 'stream.create']) call(name);
  call('env.bind', '[double]');
  call('env.region.read', '[result]');
  lines.push('stream-tools result prefix_executions=1 answer=42', ...measurements);
  checkTools(lines);
  assert.throws(() => checkTools(lines.slice(0, -1)), /measurement/);
  assert.throws(() => checkTools(lines.map(l => l === binding ? l.replace(activity, 'activity_' + '9'.repeat(32)) : l)),
    /different execution/);
});
