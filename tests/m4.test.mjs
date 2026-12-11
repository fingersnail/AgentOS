import assert from 'node:assert/strict';
import test from 'node:test';
import { checkChart, checkHandoff } from './demo.mjs';
import { fixedAssignment } from './model-scripts/assignment.mjs';
import demoScript, { averages, csv } from './model-scripts/demo.mjs';
import { checkDependencies, reviewCheck } from './review.mjs';
import { objectId } from './object-id.mjs';

const id = (type, n) => type + '_' + String(n).padStart(32, '0');
const recipient = id('agent', 3);
test('D21 object types accept hyphens and underscores and retain the exact lowercase suffix', () => {
  assert.match(id('stream-flow', 1), objectId);
  assert.match(id('output_with-hyphen', 2), objectId);
  for (const value of [id('', 1), id('two words', 2), 'x_' + 'A'.repeat(32), 'x_' + '1'.repeat(33)]) {
    assert.doesNotMatch(value, objectId);
  }
});
const rosterText = rows => '分工与积压\n' + JSON.stringify(rows);
const statsWorker = {number: 1, recipient, responsibility: '分类统计'};
const modelRequest = (system, content, tools = []) => ({
  messages: [{ role: 'system', content: system }, { role: 'user', content }], tools,
});

test('a renamed dependency on runtime is still a dependency and remains permitted for the composition root', () => {
  const entry = (name, path, dependencies = []) => ({ name, manifest_path: '/root/' + path + '/Cargo.toml', dependencies });
  const dependency = { name: 'runtime', rename: 'local', kind: null };
  const agents = [entry('runtime','runtime/agent'), entry('assembly','agents/install',[dependency]), entry('worker','agents/worker')];
  checkDependencies(agents, '/root');
  agents[2].dependencies.push(dependency);
  assert.throws(() => checkDependencies(agents, '/root'), /worker -> runtime/);
});

test('review probes reject a poll-dispatch during a model wait and an output commit that lost a concurrent writer', () => {
  const request = id('request', 7);
  const wait = { request, activity: id('activity', 3), wait_kind: 'model', wait_target: request, completed_request: request,
    dispatches_while_pending: 0, resumptions: 1 };
  reviewCheck('review-15', wait);
  assert.throws(() => reviewCheck('review-15', { ...wait, dispatches_while_pending: 1 }));
  const retry = { context: id('context',2), attempts: ['partial','complete'], history: ['original','parallel writer','complete'],
    writer_commits: 1, output_commits: 1, billed_outputs: 1 };
  reviewCheck('review-16', retry);
  assert.throws(() => reviewCheck('review-16', { ...retry, history: ['original','complete'] }));
});

test('fixed task assignments preserve the delivery environment across both coordinator paths', () => {
  const request = modelRequest('管家', rosterText([statsWorker]));
  for (const role of ['steward', 'router']) {
    for (const delivery of [{environment:'program'}, {environment:'compute', outputs:['/result']}, {environment:'general'}]) {
      const decision = fixedAssignment(request, role, delivery);
      assert.equal(decision.environment, delivery.environment);
      assert.deepEqual(decision.outputs, delivery.outputs);
      assert.equal(decision.choice ?? decision.candidates[0], 1);
    }
  }
});

test('route and steward select the identified candidate, and the facade cannot call the provider', () => {
  const roles = [];
  const next = demoScript((kind, value) => { if (kind === 'model') roles.push(value); });
  const input = '按类别统计\n' + rosterText([{number:1, recipient:id('agent', 8), responsibility:'归档'}, {...statsWorker, number:2}]);
  assert.equal(JSON.parse(next(modelRequest('你是管家', input)).text).candidates[0], 2);
  assert.equal(JSON.parse(next(modelRequest('你是路由', input)).text).choice, 2);
  assert.deepEqual(roles, ['steward', 'router']);
  assert.throws(() => next(modelRequest('门面', 'test')), /unrecognized mock role/);
  assert.throws(() => next(modelRequest('unknown', 'test')), /tools=/);
});

test('chart bars must contain both independently computed means', () => {
  const chart = '<button data-category="A" data-mean="3">A</button><button data-category="B" data-mean="6">B</button>';
  assert.deepEqual(averages(csv), { A: 3, B: 6 });
  assert.deepEqual(checkChart(chart), averages(csv));
  assert.throws(() => checkChart(chart.replace('mean="3"', 'mean="6"')));
});

test('worker repairs both stops and publishes only after a successful statistics readback', () => {
  const trace = [];
  const next = demoScript((kind, value) => trace.push([kind, value]));
  next(modelRequest('router', '按类别统计\n' + rosterText([statsWorker])));
  const signatures = { 'env.create': 0, 'env.declare': 4, 'env.bind': 3, 'env.region.write': 4,
    'stream.submit': 2, 'stream.create': 2, 'stream.start': 2, 'stream.edit': 5, 'env.region.read': 4, 'display.publish': 3 };
  const tools = Object.entries(signatures).map(([name, n]) => ({ function: { name, parameters: {
    required: Array.from({ length: n }, (_, i) => 'a' + i),
  } } }));
  const r = modelRequest('statistics worker', csv, tools);
  const env = id('environment', 4), flow = id('stream-flow', 5), display = id('display', 6);
  const means = Buffer.alloc(16);
  means.writeBigUInt64LE(3n); means.writeBigUInt64LE(6n, 8);
  for (let i = 0; i < 15; i++) {
    const call = next(r).tool_calls[0];
    const args = JSON.parse(call.arguments);
    const result = { 'env.create': [env], 'env.declare': [i], 'stream.submit': [Array(32).fill(i)],
      'stream.create': [flow], 'stream.start': [id('activity', 7)], 'env.region.read': [[...means]], 'display.publish': [display] }[call.name] ?? [];
    r.messages.push({ role: 'assistant', tool_calls: [{ id: call.id, function: { name: call.name, arguments: call.arguments } }] },
      { role: 'tool', tool_call_id: call.id, content: JSON.stringify(result) });
    if (call.name === 'stream.start') r.messages.push({ role: 'user', content: flow + ' ' + env + ' 出口 0 开放' });
    if (call.name === 'stream.edit') r.messages.push({ role: 'user', content: flow + ' ' + env + ' 开放区域 means' });
    if (call.name === 'display.publish') assert.deepEqual(checkChart(args.a2), averages(csv));
  }
  assert(next(r).text.join('').includes('柱状图'));
  r.messages.push({ role: 'user', content: display + ' pick {"category":"A"}' });
  assert.match(next(r).text, /3/);
  assert.deepEqual(trace.filter(([k]) => k.includes('-miss')).map(([k]) => k), ['code-miss', 'binding-miss']);
});

test('handoff, model identities and the click belong to the selected worker and exact display revision', () => {
  const browser = { original: id('message', 1), current: { id: id('display', 4), version: '2' } };
  const input = id('handoff_input-record', 9);
  const rows = [{ kind: 'model', role: 'steward', agent: id('agent', 2) },
    { kind: 'model', role: 'worker', agent: recipient }];
  const model = rows.map(r => ({ kind: 'model', value: r.role }));
  rows.push({ kind: 'handoff', message: browser.original, recipient, input },
    { kind: 'display', owner: recipient, input, revision: browser.current },
    { kind: 'interaction', recipient, revision: browser.current, operation: 'pick', content: { category: 'A' } });
  model.push({ kind: 'route', value: recipient }, { kind: 'publish', value: browser.current.id }, { kind: 'interaction' });
  checkHandoff(rows, browser, model);
  assert.throws(() => checkHandoff([...rows.slice(0, -1), { ...rows.at(-1), recipient: id('agent', 8) }], browser, model));
});
