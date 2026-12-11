import assert from 'node:assert/strict';
import test from 'node:test';
import * as example from './scenarios/stream-example.mjs';
import * as trial from './scenarios/stream-trial.mjs';
import * as checkpoint from './scenarios/stream-checkpoint.mjs';
import * as dispatch from './scenarios/dispatch-smp.mjs';
import * as sleepers from './scenarios/agent-wake-1000.mjs';
import * as web from './scenarios/web-echo.mjs';
import * as measuredEcho from './scenarios/measure-echo.mjs';

// Feed serialized observations into the same readers used on QEMU's COM1.
function serial(name, records) {
  const lines = [...records.map((r, i) => JSON.stringify({ time_ns: String(i), ...r })), 'end'];
  return { async expectLine(pattern) {
    assert(lines.length, 'fixture serial ended');
    const line = 'm2 ' + name + ' ' + lines.shift();
    assert.match(line, pattern);
    return line;
  } };
}

test('paper example correlates code and binding waits, loop revisions, results and measured subjects', async () => {
  const flow = 'main';
  const activity = 'running';
  const code = { flow, activity, exit: 'stats', frame: 'frame' };
  const binding = { flow, activity, env: 'env', name: 'summarize', pc: '7', args: ['result'] };
  const records = [
    { kind: 'replace', flow, agent: 'optimizer', old_version: '1', new_version: '2' },
    { kind: 'current-iteration', flow, version: '1' },
    { kind: 'next-iteration', flow, version: '2' },
    { kind: 'code-miss', ...code, event: 'missing code' },
    { kind: 'code-fill', flow, exit: 'stats', agent: 'builder', fragment: 'stats.v1', cause: 'missing code' },
    { kind: 'code-resume', ...code, fragment: 'stats.v1' },
    { kind: 'binding-miss', ...binding, event: 'missing binding' },
    { kind: 'binding-fill', env: 'env', name: 'summarize', implementation_flow: 'fn', cause: 'missing binding' },
    { kind: 'binding-retry', ...binding, implementation_flow: 'fn' },
    { kind: 'result-written', flow, region: 'shared' },
    { kind: 'report-read', region: 'shared', agent: 'reporter', counts: { A: 2, B: 1 }, means: { A: 3, B: 6 } },
  ];
  const measurements = records.map((r, i) => ({
    kind: 'measure', point: r.kind, cpu: 0, time_ns: String(i),
    object: r.region ?? r.env ?? r.flow, activity: r.activity, cause: r.event ?? r.cause,
  })).reverse();
  const run = () => example.run(serial('stream-example', [...records, ...measurements]));
  await run();
  measurements[0].object = 'different region';
  await assert.rejects(run(), /expected one measurement for report-read/);
  measurements[0].object = 'shared';
  records.find(r => r.kind === 'binding-retry').pc = '0';
  await assert.rejects(run(), /pc/);
});

test('trial commits changed edges, preserves main data and stays at the fork frame before commit', async () => {
  const ids = { main: 'main', trial: 'copy' };
  const records = [
    { kind: 'fork', ...ids, frame: 'p', trial_frame: 'p', main_bytes: [1], trial_bytes: [1], main_version: '1' },
    { kind: 'trial-ran', ...ids, frame: 'p', main_bytes: [1], trial_bytes: [2], main_version: '1', trial_version: '2' },
    { kind: 'commit', ...ids, trial_version: '2' },
    { kind: 'main-boundary', main: 'main', main_bytes: [1], version: '2' },
  ];
  const run = () => trial.run(serial('stream-trial', records));
  await run();
  records[3].main_bytes = [2];
  await assert.rejects(run(), /main_bytes/);
});

test('swapped sleepers resume once per subscriber with the saved state and one coalesced event', async () => {
  const target = 'object';
  const agents = ['a', 'b', ...Array.from({ length: 998 }, (_, i) => 'other-' + i)];
  const records = [
    { kind: 'subscribed', target, sleepers: 1000, resident_bytes: 256000, subscribers: ['a', 'b'] },
    ...['a', 'b'].map(agent => ({ kind: 'evicted', agent, state_hash: 'state-' + agent, duration_ns: '8' })),
    { kind: 'sleeper-memory', agents, resident_bytes: agents.map(() => 80) },
    ...['e1', 'e2'].map(event => ({ kind: 'published', target, event, event_kind: 'object.updated' })),
    ...['a', 'b'].flatMap(agent => [
      { kind: 'restored', agent, state_hash: 'state-' + agent, duration_ns: '5' },
      { kind: 'wake', agent, target, events: ['e2'], activity: 'run-' + agent, latency_ns: '12' },
    ]),
    { kind: 'summary', resident_before: 256000, resident_after: 80000, false_wakes: 0, missed_wakes: 0,
      evictions: 1000, eviction_ns: '8000', loads: 2, load_ns: '10', max_wake_ns: '12' },
  ];
  const run = () => sleepers.run(serial('agent-wake-1000', records));
  await run();
  records.at(-1).max_wake_ns = '13';
  await assert.rejects(run(), /per-wake latency/);
  records.at(-1).max_wake_ns = '12';
  agents[2] = 'a';
  await assert.rejects(run(), /duplicate sleeper memory/);
  agents[2] = 'other-0';
  records.push({ ...records.find(r => r.kind === 'wake'), agent: 'unsubscribed' });
  await assert.rejects(run(), /extra, duplicate or missing wake/);
});

test('a timer checkpoint yields to another activity on the same CPU and resumes its saved instruction', async () => {
  const loop = { cpu: 0, activity: 'loop' };
  const frame = { pc: '12', frame: 'saved' };
  const records = [
    { kind: 'loop-running', ...loop }, { kind: 'timer', ...loop },
    { kind: 'checkpoint-yield', ...loop, ...frame }, { kind: 'other-completed', cpu: 0, activity: 'other' },
    { kind: 'loop-resumed', ...loop, ...frame },
  ];
  const run = () => checkpoint.run(serial('stream-checkpoint', records));
  await run();
  records[4].pc = '0';
  await assert.rejects(run(), /pc/);
});

test('SMP dispatch requires two active CPUs and holds the waiter until the dependency finishes', async () => {
  const wait = { activity: 'a', on: 'b' };
  const records = [
    { kind: 'dispatch', cpu: 0, activity: 'a' }, { kind: 'wait', ...wait },
    { kind: 'dispatch', cpu: 1, activity: 'b' }, { kind: 'dependency-finished', activity: 'b' },
    { kind: 'released', ...wait }, { kind: 'dispatch', cpu: 0, activity: 'a' },
  ];
  const run = () => dispatch.run(serial('dispatch-smp', records));
  await run();
  records[2].cpu = 0;
  await assert.rejects(run(), /one CPU/);
  records[2].cpu = 1;
  records.splice(3, 0, records[0]);
  await assert.rejects(run(), /waiting activity dispatched/);
});

test('browser exchange associates its reply with the new original and the same serial activity', async () => {
  const message = 'message_' + '1'.repeat(32);
  const output = { id: 'output_' + '2'.repeat(32), version: '3' };
  const unrelated = 'message_' + '4'.repeat(32);
  async function run(wrongOriginal) {
    let trace;
    const frames = [{ type: 'current' }, { type: 'ready' }];
    const socket = {
      send(raw) {
        const { request, command: { type, text } } = JSON.parse(raw);
        assert.equal(type, 'message');
        const reply = { type: 'projection', kind: 'reply', text, output };
        frames.push({ ...reply, message: unrelated }, { type: 'original', text, message }, { type: 'result', request, values: [] });
        if (!wrongOriginal) frames.push({ ...reply, message });
        trace = serial('web-echo', [
          { kind: 'input', text, message, event: 'new' },
          { kind: 'wake', message, event: 'new', agent: 'echo', activity: 'running' },
          { kind: 'reply', message, agent: 'echo', activity: 'running', output },
        ]);
      },
      async receive() { assert(frames.length, 'closed before matching reply'); return JSON.stringify(frames.shift()); },
      close() {},
    };
    await web.run({
      expectLine(line) { if (line === 'webgw: ready') return line; return trace.expectLine(line); },
      http(path) {
        assert.equal(path, '/');
        return new Response('<textarea></textarea>', { headers: { 'content-type': 'text/html' } });
      },
      websocket(path) { assert.equal(path, '/ws/v1'); return socket; },
      sendLine(line) { assert.equal(line, 'quit'); },
    });
  }
  await run(false);
  await assert.rejects(run(true), /closed before matching reply/);
});

test('decoded echo requires a complete event chain for each message and both activity lifecycles', async () => {
  const hex = text => Buffer.from(text).toString('hex');
  const ref = (kind, n) => hex(kind) + '.' + n.toString(16).padStart(32, '0');
  function guest(change = '') {
    const data = ['echo from A', 'smoke: ok', 'measure begin'];
    let count = 0;
    function record(kind, object, activity, cause, time) {
      count++;
      data.push(`measure record ${time} 0 x${hex(kind)} ${object} ${activity} ${cause} 0`);
    }
    for (const n of [1, 2]) {
      const event = ref('event', n);
      const owner = ref('agent', n + 2);
      const activity = ref('activity', n + 4);
      const notice = ref('event', n + 8);
      const t = n * 10;
      const sender = n === 2 && change !== 'unrelated reply' ? ref('activity', 5) : '-';
      record('event.produced', event, sender, sender, t);
      record('event.matched', ref('subscription', n), sender, event, t + 1);
      record('event.delivered', n === 2 && change === 'wrong owner' ? ref('agent', 3) : owner,
        sender, event, t + (n === 2 && change === 'late delivery' ? 7 : 2));
      record('activity.state.created', owner, activity, notice, t + 3);
      record('event.produced', notice, activity, n === 2 && change === 'unrelated input' ? ref('event', 99) : event, t + 4);
      record('activity.state.ready', owner, activity, ref('event', n + 12), t + 4);
      record('activity.state.running', owner, activity, ref('event', n + 16), t + 5);
      record('activity.state.completed', owner, activity, ref('event', n + 20), t + 12);
    }
    if (change === 'lost') data.push('measure lost 0 1');
    data.push('measure end ' + count, 'measure-echo: ok');
    return { expectLine(expected) {
      const line = data.shift();
      if (typeof expected === 'string') assert.equal(line, expected);
      else assert.match(line, expected);
      return line;
    } };
  }
  await measuredEcho.run(guest());
  for (const [change, failure] of [
    ['wrong owner', /different agent/], ['late delivery', /event.delivered before activity.state.created/],
    ['unrelated input', /missing production/], ['unrelated reply', /first activity/], ['lost', /lost samples/],
  ]) await assert.rejects(measuredEcho.run(guest(change)), failure);
});
