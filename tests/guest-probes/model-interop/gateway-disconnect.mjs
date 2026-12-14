// Run with AGENT_OS_KERNEL pointing to a production kernel built from this tree.
import assert from 'node:assert/strict';
import { writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { withGuestModel } from '../../guest-model.mjs';
import { runScenario } from '../../qemu.mjs';

const cwd = fileURLToPath(new URL('../../../', import.meta.url)).replace(/\/$/, '');
const kernel = process.env.AGENT_OS_KERNEL;
assert(kernel, 'set AGENT_OS_KERNEL');

const name = 'web-gateway';
const next = async socket => JSON.parse(await socket.receive());
async function connect(guest) {
  const socket = await guest.websocket('/ws/v1', { recoverable: true });
  const history = [];
  for (;;) {
    const e = await next(socket);
    if (e.type === 'ready') return { socket, history };
    if (e.type === 'original') history.push(e.message);
  }
}

async function reply(socket) {
  for (;;) {
    const e = await next(socket);
    if (e.type === 'projection' && e.kind === 'reply') return e;
  }
}

async function check({ cutTool = false, loseNext = false, delay = 0, reconnect = false }) {
  const received = Promise.withResolvers();
  const resume = Promise.withResolvers();
  const sockets = [];
  const first = {
    tool_calls: [{ id: 'declare', name: 'work.declare_delivery',
      arguments: '{"mode":"ordinary","outputs":"[]"}' }],
    first_token_ms: delay,
  };
  if (cutTool) first.disconnect_after = 1;
  const script = [first];
  if (!cutTool) script.push({ text: 'complete' });
  if (loseNext) script.push({
    tool_calls: [{ ...first.tool_calls[0], id: 'independent' }],
  }, { text: 'independent reply' });
  const expected = script.length;
  await withGuestModel(() => {
    assert(script.length, 'unexpected extra model POST');
    return script.shift();
  }, async (requests, port, server) => {
    server.on('request', req => sockets.push(req.socket));
    await runScenario(name, {
      network: true, smp: 2, memoryMiB: 2048, diskMiB: 128,
      async runSequence(boot, { directory }) {
        const config = join(directory, 'gateway.cfg');
        await writeFile(config, [
          `MODEL_BASE_URL=http://10.0.2.2:${port}/v1`, 'MODEL_NAME=mock',
          'GATEWAY_WORKERS=1', 'GATEWAY_TRACE=1', '',
        ].join('\n'));
        await boot(name, async guest => {
          const roster = await guest.expectLine(/^webgw: workers /);
          const [worker] = JSON.parse(roster.slice('webgw: workers '.length)).workers;
          await guest.expectLine('webgw: ready');
          let { socket } = await connect(guest);
          const send = (request, body) => socket.send(JSON.stringify({
            request, command: { type: 'message', text: `@${worker}: ${body}` },
          }));
          send(1, 'reply once');
          let message;
          if (reconnect) {
            // Only the observer disconnects here. It reads the original back
            // from history while the model peer holds the accepted POST.
            await received.promise;
            socket.close();
            const restored = await connect(guest);
            assert.equal(restored.history.length, 1);
            [message] = restored.history;
            socket = restored.socket;
          }
          resume.resolve();
          const answer = await reply(socket);
          if (reconnect) assert.equal(answer.message, message);
          if (cutTool || loseNext) assert.match(answer.text, /outcome is unknown/);
          else assert.equal(answer.text, 'complete');
          assert.equal(requests.length, cutTool ? 1 : 2);
          if (!cutTool) {
            const results = requests[1].messages.filter(m => m.role === 'tool');
            assert.deepEqual(results.map(r => r.tool_call_id), ['declare']);
          }
          const executed = cutTool ? [] : [answer.message];
          if (loseNext) {
            // A lost reply must not poison the next, independent submission.
            send(2, 'another task');
            const other = await reply(socket);
            assert.notEqual(other.message, answer.message);
            assert.equal(other.text, 'independent reply');
            assert.notEqual(sockets[1], sockets[2]);
            assert.equal(requests[3].messages.filter(m => m.role === 'tool').at(-1).tool_call_id, 'independent');
            executed.push(other.message);
          }
          await guest.sendLine('quit');
          const lines = await guest.serialMatching(/^m4 demo \{/);
          const trace = lines.map(line => JSON.parse(line.slice(8)));
          const tools = trace.filter(row => row.kind === 'tool-call' || row.kind === 'tool');
          assert.deepEqual(tools.map(row => [row.message, row.kind, row.tool]), executed.flatMap(id => [
            [id, 'tool-call', 'work.declare_delivery'], [id, 'tool', 'work.declare_delivery'],
          ]));
          for (const row of tools) if (row.kind === 'tool') assert.equal(row.success, true);
          assert.equal(requests.length, expected);
          assert.equal(new Set(requests.map(r => JSON.stringify(r))).size, requests.length);
          assert.equal(trace.filter(row => row.kind === 'model').length, requests.length);
          console.log({ cutTool, loseNext, delay, reconnect, posts: requests.length,
            connections: new Set(sockets).size, executions: tools.length / 2, reply: answer.text });
        }, { config });
      },
    }, { cwd, runner: join(cwd, 'tools/run-qemu.sh'), kernel, timeoutMs: delay + 20000, sparse: true });
  }, {
    beforeReply() {
      received.resolve();
      if (loseNext && sockets.length === 2) sockets[1].destroy();
      return resume.promise;
    },
  });
}

await check({ cutTool: true, delay: 100, reconnect: true });
await check({ loseNext: true });
await check({ delay: 90845, reconnect: true });
