import { uartCounts, checkUartRun } from './uart-counts.mjs';
import assert from 'node:assert/strict';
import { objectId } from './object-id.mjs';
import { demoIntervals } from './demo-timing.mjs';
import { withGuestModel } from './guest-model.mjs';
import demoScript, { averages, clickReply, csv, groups, prompt } from './model-scripts/demo.mjs';

export function checkChart(html) {
  const observed = {};
  for (const tag of html.match(/<button\b[^>]*>/gi) ?? []) {
    const k = /\bdata-category="([AB])"/.exec(tag)?.[1];
    if (!k) continue;
    assert(!Object.hasOwn(observed, k), 'duplicate bar ' + k);
    const value = /\bdata-mean="(\d+)"/.exec(tag);
    assert(value, 'bar must expose its plotted value: ' + tag);
    observed[k] = Number(value[1]);
  }
  assert.deepEqual(observed, averages(csv));
  return observed;
}

async function update(socket) {
  const msg = JSON.parse(await socket.receive());
  assert.notEqual(msg.type, 'error', msg.reason);
  return msg;
}

export async function visit(guest, mark = () => {}) {
  const socket = await guest.websocket('/ws/v1');
  let original, current, projected, progress = false, ack = false;
  try {
    while ((await update(socket)).type !== 'ready') { /* history precedes ready */ }
    mark('send');
    socket.send(JSON.stringify({ request: 1, command: { type: 'message', text: prompt } }));
    while (!ack || !current || !projected || !progress) {
      const e = await update(socket);
      if (e.type === 'original' && e.text === prompt) {
        assert.match(e.message, /^message_[a-f0-9]{32}$/);
        assert.equal(original ?? e.message, e.message);
        original = e.message;
        mark('original');
      }
      if (e.type === 'result' && e.request === 1) { assert.deepEqual(e.values, []); ack = true; }
      if (e.type === 'current' && e.display) { current = e.display.revision; mark('current'); }
      if (e.type === 'projection' && original && e.message === original) {
        assert.match(e.output.id, objectId);
        if (e.kind === 'progress' && e.text?.trim()) { progress = true; mark('progress'); }
        if (e.kind === 'reply' && e.text?.trim() && e.displays?.length) {
          assert.equal(e.displays.length, 1);
          projected = e.displays[0].revision;
          mark('reply');
        }
      }
    }
    assert.deepEqual(current, projected, 'current display must be the exact version in the reply');
    assert.match(current.id, /^display_[a-f0-9]{32}$/);
    assert.match(current.version, /^(?:0|[1-9]\d*)$/);
    const page = await guest.http('/display/' + current.id + '/' + current.version + '/index.html');
    assert.equal(page.status, 200);
    assert.match(page.headers.get('content-type') ?? '', /^text\/html\b/i);
    const values = checkChart(await page.text());
    mark('display');
    mark('click');
    socket.send(JSON.stringify({ request: 2, command: { type: 'interact', display: current, operation: 'pick', content: { category: 'A' } } }));
    let answered = false;
    ack = false;
    while (!ack || !answered) {
      const e = await update(socket);
      if (e.type === 'result' && e.request === 2) { assert.deepEqual(e.values, []); ack = true; }
      if (e.type === 'projection' && e.message === original && e.kind === 'reply' && e.text === clickReply) {
        answered = true;
        mark('click-reply');
      }
    }
    return { original, current, values };
  } finally { socket.close(); }
}

export function checkHandoff(rows, browser, model) {
  const one = kind => {
    const found = rows.filter(r => r.kind === kind);
    assert.equal(found.length, 1, 'expected one guest ' + kind + ', observed ' + found.length);
    return found[0];
  };
  const handoff = one('handoff');
  assert.equal(handoff.message, browser.original);
  assert.match(handoff.input, objectId);
  assert.notEqual(handoff.input, handoff.message);
  assert.equal(handoff.recipient, model.find(e => e.kind === 'route')?.value);
  const actors = new Map();
  const requests = rows.filter(r => r.kind === 'model');
  assert(!requests.some(r => r.role === 'router'), 'one qualified candidate should bypass the router');
  for (const role of ['steward', 'worker']) {
    const seen = requests.filter(r => r.role === role);
    assert(seen.length > 0, 'missing guest model evidence for ' + role);
    assert.equal(seen.length, model.filter(e => e.kind === 'model' && e.value === role).length, role + ' request count');
    assert.match(seen[0].agent, /^agent_[a-f0-9]{32}$/);
    assert(seen.every(r => r.agent === seen[0].agent), 'role changed agent during the task');
    actors.set(role, seen[0].agent);
  }
  assert.equal(requests.length, model.filter(e => e.kind === 'model').length);
  assert.equal(new Set(actors.values()).size, 2);
  assert.equal(actors.get('worker'), handoff.recipient);
  const display = one('display');
  assert.equal(display.owner, handoff.recipient);
  assert.equal(display.input, handoff.input);
  assert.deepEqual(display.revision, browser.current);
  assert.equal(model.find(e => e.kind === 'publish')?.value, display.revision.id);
  const interaction = one('interaction');
  assert.equal(interaction.recipient, display.owner);
  assert.deepEqual(interaction.revision, display.revision);
  assert.deepEqual([interaction.operation, interaction.content], ['pick', { category: 'A' }]);
  assert.equal(model.filter(e => e.kind === 'interaction').length, 1);
}

export async function demoBoot(boot, drive, measureTimings = false, trace = true) {
  const model = [];
  const hostTimes = new Map();
  const mark = kind => {
    if (measureTimings && !hostTimes.has(kind)) hostTimes.set(kind, process.hrtime.bigint());
  };
  const script = demoScript((kind, value) => { model.push({ kind, value }); mark(kind, value); });
  return withGuestModel(script, async () => {
    const chunks = [];
    let bytes = 0;
    const onUart = trace ? undefined : chunk => { chunks.push(chunk); bytes += chunk.length; };
    const { rows, browser } = await boot('m4-demo', async guest => {
      await guest.expectLine('webgw: ready');
      const browser = await drive(guest, mark);
      const quitAt = bytes;
      await guest.sendLine('quit');
      const lines = await guest.serialMatching(trace ? /^m4 demo \{|^m4-demo: ok$/ : /^m4-demo: ok$/);
      assert.equal(lines.pop(), 'm4-demo: ok');
      if (!trace) {
        const counts = uartCounts(chunks, quitAt, 1);
        guest.observe('D48 UART ' + JSON.stringify(counts));
        checkUartRun(counts);
      }
      return { browser, rows: lines.map(line => JSON.parse(line.slice('m4 demo '.length))) };
    }, { demoTrace: trace, onUart });
    if (trace) checkHandoff(rows, browser, model);
    return { values: groups.map(k => browser.values[k]),
      timings: trace && measureTimings ? demoIntervals(rows, browser, hostTimes) : [] };
  });
}
