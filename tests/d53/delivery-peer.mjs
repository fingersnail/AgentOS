import assert from 'node:assert/strict';
import { workerToolbox } from '../host/agents/worker-toolbox.mjs';
import { measuredBoot } from '../d52/web.mjs';
import { fixedBatch } from '../fixed-chat.mjs';
import { cases } from '../tool-roundtrips.mjs';
import { gatewayDelivery } from './gateway.mjs';

const files = ['d47-shared.txt', ...Array.from({length: 6}, (_, j) => 'seed-' + j + '.txt')];

function fileList(values) {
  assert(values.every(v => v.kind === 'text'));
  assert.deepEqual(values.map(v => v.value).sort(), files);
}

// One request in flight. The same socket sees ordered conversation events while
// it waits for each correlated result. Only completed file lists count as reads.
async function readDuringDelivery(socket, tasks, guest) {
  const originals = [], replies = [], ids = new Map(), finals = new Set();
  let outstanding = false, request = 0, reads = 0;
  while (replies.length < tasks.length || outstanding || !reads) {
    const e = JSON.parse(await socket.receive());
    if (e.type === 'original') {
      const index = tasks.findIndex(t => t.prompt === e.text);
      if (index < 0) continue;
      assert.match(e.message, /^message_[a-f0-9]{32}$/);
      assert.equal(index, originals.length, 'original delivery order');
      assert(!ids.has(e.message));
      ids.set(e.message, index);
      originals.push(e.message);
    } else if (e.type === 'projection' && e.kind === 'reply') {
      const index = ids.get(e.message);
      assert.notEqual(index, undefined, 'reply before its original');
      const expected = tasks[index].expected;
      if (e.text !== expected) {
        guest.observe('d53 unexpected-reply ' + JSON.stringify({index, message: e.message, expected, actual: e.text}));
        assert.fail('reply for submitted message ' + index + ' (' + e.message + '): ' + JSON.stringify(e.text) +
          ', expected ' + JSON.stringify(expected));
      }
      if (!finals.has(e.message)) {
        finals.add(e.message);
        replies.push(e.message);
      }
    } else if (e.type === 'result' || e.type === 'error') {
      assert(outstanding, 'unexpected peer response');
      assert.equal(e.request, request);
      assert.notEqual(e.type, 'error', e.reason);
      fileList(e.values);
      reads++;
      outstanding = false;
    }
    if (!outstanding && replies.length && (replies.length < tasks.length || !reads)) {
      // The files command is defined only for delivered messages.
      const message = replies[0];
      outstanding = true;
      socket.send(JSON.stringify({request: ++request, command: {type: 'files', message}}));
    }
  }
  guest.observe('d53 value peer_file_reads ' + reads);
  return {originals, replies, request};
}

async function verifyFiles(socket, tasks, {originals, request}, guest) {
  async function query(command) {
    socket.send(JSON.stringify({request: ++request, command}));
    for (;;) {
      const e = JSON.parse(await socket.receive());
      assert.notEqual(e.type, 'error', e.reason);
      if (e.type !== 'result') continue;
      assert.equal(e.request, request);
      return e.values;
    }
  }
  for (const [index, message] of originals.entries()) {
    fileList(await query({type: 'files', message}));
    for (const [j, path] of files.entries()) {
      const [length, bytes, origin] = await query({type: 'export', message, path});
      const expected = j ? Buffer.from([index, j - 1, 255]) : Buffer.from(tasks[index].expected);
      assert.equal(length.kind, 'u64');
      assert.equal(Number(length.value), expected.length);
      assert.equal(bytes.kind, 'bytes');
      assert.deepEqual(Buffer.from(bytes.value), expected);
      assert.equal(origin.kind, 'object');
    }
    guest.observe('d53 verified-files ' + index + ' ' + files.length);
  }
}

export const gatewayDeliveryPeer = {
  ...gatewayDelivery,
  async runSequence(boot, {directory}) {
    const tasks = Array.from({length: 4}, (_, i) => ({
      ...cases('file')[i % 2],
      attachments: files.slice(1).map((path, j) => ({path, bytes: [i, j, 255]})),
    }));
    await fixedBatch(measuredBoot(boot, directory, 'tools'), tasks, {
      files: await workerToolbox(directory),
      async withSession(guest, submitted, send) {
        const peer = await guest.websocket('/ws/v1');
        try {
          let e;
          do {
            e = JSON.parse(await peer.receive());
            assert.notEqual(e.type, 'error', e.reason);
          } while (e.type !== 'ready');
          const [order, rows] = await Promise.all([readDuringDelivery(peer, submitted, guest), send()]);
          assert.deepEqual(order.originals, rows.map(row => row.message));
          const delivered = [...rows].sort((a, b) => a.end_ns - b.end_ns);
          assert.deepEqual(order.replies, delivered.map(row => row.message), 'peer and sender saw different final order');
          guest.observe('d53 delivery-order ' + JSON.stringify({originals: rows.map(r => r.id), replies: delivered.map(r => r.id)}));
          await verifyFiles(peer, submitted, order, guest);
          return rows;
        } finally { peer.close(); }
      },
      afterGateway(guest) { guest.observe('d53 checked gateway-delivery-peer'); },
    });
  }
};
