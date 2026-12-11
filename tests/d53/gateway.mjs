import assert from 'node:assert/strict';
import { workerToolbox } from '../host/agents/worker-toolbox.mjs';
import { fixedBatch } from '../fixed-chat.mjs';
import { cases } from '../tool-roundtrips.mjs';

async function receive(socket) {
  const event = JSON.parse(await socket.receive());
  assert.notEqual(event.type, 'error', event.reason);
  return event;
}

async function command(socket, request, payload) {
  socket.send(JSON.stringify({request, command: payload}));
  for (;;) {
    const event = await receive(socket);
    if (event.type === 'result' && event.request === request) return event.values;
  }
}

async function deliveries(peer, guest, tasks, firstDelivered) {
  const ids = new Map();
  const originals = [], replies = [], output = [];
  let progress;
  while (replies.length < tasks.length) {
    const event = await receive(peer);
    if (event.type === 'original') {
      const index = tasks.findIndex(t => t.prompt === event.text);
      if (index === -1) continue;
      assert(!ids.has(event.message));
      ids.set(event.message, index);
      originals.push(index);
      if (!progress) progress = (async () => {
        const page = await guest.http('/');
        assert.equal(page.status, 200);
        assert.match(await page.text(), /<textarea\b/i);
      })().then(() => null, error => error);
    }
    if (event.type === 'projection' && event.kind === 'reply' && ids.has(event.message)) {
      const index = ids.get(event.message);
      assert(!replies.includes(index));
      assert.equal(event.text, tasks[index].expected);
      replies.push(index);
      if (index === 0) firstDelivered.resolve();
      output[index] = event.message;
    }
  }
  const error = await progress;
  if (error) throw error;
  guest.observe('d53 delivery-order ' + JSON.stringify({originals, replies}));
  assert.deepEqual(originals, [0, 1]);
  assert.deepEqual(replies, [0, 1]);
  let request = 0;
  for (const [index, message] of output.entries()) {
    const files = await command(peer, ++request, {type:'files', message});
    assert(files.every(v => v.kind === 'text'));
    const paths = files.map(v => v.value).sort();
    const seed = 'seed-' + index + '.txt';
    assert.deepEqual(paths, ['d47-shared.txt', seed]);
    for (const path of paths) {
      const [length, bytes, origin] = await command(peer, ++request, {type:'export', message, path});
      const expected = path === seed ? Buffer.from([index, 0, 255]) : Buffer.from(tasks[index].expected);
      assert.equal(length.kind, 'u64');
      assert.equal(Number(length.value), expected.length);
      assert.equal(bytes.kind, 'bytes');
      assert.deepEqual(Buffer.from(bytes.value), expected);
      assert.equal(origin.kind, 'object');
      guest.observe('d53 delivered-file ' + JSON.stringify({index, path, hex: expected.toString('hex')}));
    }
  }
  guest.observe('d53 value peer_replies ' + replies.length);
}

export const gatewayDelivery = {
  network: true, programFiles: true, smp: 8, memoryMiB: 1024, diskMiB: 128, timeoutSeconds: 180,
  paths: ['tests/host/agents/worker-toolbox.mjs', 'agents/install', 'components/webgw', 'runtime/harness', 'tests/fixed-chat.mjs'],
  async runSequence(boot, {directory}) {
    const tasks = cases('file');
    tasks.forEach((t, i) => { t.attachments = [{path:'seed-' + i + '.txt', bytes:[i, 0, 255]}]; });
    const firstDelivered = Promise.withResolvers();
    await fixedBatch(boot, tasks, {
      files: await workerToolbox(directory),
      beforeReply(body) {
        // Fix the provider schedule for the two concurrent messages. Allow every
        // tool operation; hold only the second worker's answer after its file read.
        const last = body.messages.findLast(m => m.role === 'assistant' && m.tool_calls?.length);
        if (last?.tool_calls[0].function.name === 'file_read' &&
            body.messages.some(m => m.role === 'user' && m.content?.includes('按类别执行验收 1。')))
          return firstDelivered.promise;
      },
      async withSession(guest, submitted, send) {
        const peer = await guest.websocket('/ws/v1');
        try {
          while ((await receive(peer)).type !== 'ready') { /* saved history */ }
          const [rows] = await Promise.all([send(), deliveries(peer, guest, submitted, firstDelivered)]);
          return rows;
        } finally { firstDelivered.resolve(); peer.close(); }
      },
      afterGateway(guest) { guest.observe('d53 checked gateway-delivery'); }
    });
  }
};

export const busyCli = {
  ...gatewayDelivery, guestProbes: true,
  async runSequence(boot, {directory}) {
    const commands = Array.from({length: 8}, () => cases('short')[0]);
    await fixedBatch(boot, commands, {
      phase: 'test-d53-cli', files: await workerToolbox(directory),
      async afterGateway(guest) {
        await guest.expectLine('d53 ok cli-dispatch');
        guest.observe('d53 checked busy-cli');
      }
    });
  }
};
