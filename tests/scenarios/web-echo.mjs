import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';
import { identifier, one, ordered, readTrace, same } from '../m2-trace.mjs';
import { objectId } from '../object-id.mjs';

export const network = true;

export async function exchange(guest) {
  const page = await guest.http('/');
  assert.equal(page.status, 200);
  assert.match(page.headers.get('content-type') ?? '', /^text\/html\b/i);
  assert.match(await page.text(), /<textarea\b/i);
  const socket = await guest.websocket('/ws/v1');
  try {
    let currentSeen = false;
    for (;;) {
      const message = JSON.parse(await socket.receive());
      assert.notEqual(message.type, 'error', message.reason);
      if (message.type === 'current') currentSeen = true;
      if (message.type === 'ready') break;
    }
    assert(currentSeen, 'missing current selection in initial history');
    const text = '回显 ' + randomUUID();
    const browser = process.env.AGENT_OS_FIREFOX_ECHO === '1';
    if (browser) {
      const driver = fileURLToPath(new URL('../fixtures/demo-browser.py', import.meta.url));
      await promisify(execFile)('python3', ['-B', driver, page.url, '-', JSON.stringify({ prompt: text, echo: true })],
        { timeout: 90000 });
      guest.observe?.('Firefox visible echo');
    } else {
      socket.send(JSON.stringify({ request: 1, command: { type: 'message', text } }));
    }
    let original;
    let acknowledged = browser;
    const replies = new Map();
    while (!acknowledged || !original || !replies.has(original)) {
      const update = JSON.parse(await socket.receive());
      if (update.type === 'error') assert.fail(update.reason);
      if (update.type === 'result' && update.request === 1) {
        assert.deepEqual(update.values, []);
        acknowledged = true;
      }
      if (update.type === 'original' && update.text === text) {
        assert.match(update.message, objectId);
        original = update.message;
      }
      if (update.type === 'projection' && update.kind === 'reply' && update.text.includes(text)) {
        assert.match(update.output.id, objectId);
        assert.match(update.output.version, /^(0|[1-9]\d*)$/);
        replies.set(update.message, update.output);
      }
    }
    return { message: original, output: replies.get(original), text };
  } finally { socket.close(); }
}

export async function run(guest) {
  await guest.expectLine('webgw: ready');
  const received = await exchange(guest);
  await guest.sendLine('quit');
  const trace = await readTrace(guest, 'web-echo');
  const input = one(trace, 'input');
  const wake = one(trace, 'wake');
  const reply = one(trace, 'reply');
  same(received, input, 'message', 'text');
  same(input, wake, 'message', 'event');
  identifier(wake.event, 'input event');
  identifier(wake.agent, 'echo Agent');
  identifier(wake.activity, 'echo activity');
  same(wake, reply, 'message', 'agent', 'activity');
  same(received, reply, 'output');
  ordered(trace, input, wake, reply);
}
