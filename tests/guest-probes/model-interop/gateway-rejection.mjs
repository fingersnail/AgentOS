// Run with AGENT_OS_KERNEL set to the production kernel. An exhausted mock
// returns HTTP 409 for every subsequent POST, including any reassignment.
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
const declare = { tool_calls: [{ id: 'delivery', name: 'work.declare_delivery',
  arguments: '{"mode":"ordinary","outputs":"[]"}' }] };

async function check(script, expectedRoles, expectedReply) {
  await withGuestModel(script, async (requests, port, server) => {
    const statuses = [];
    server.on('request', (_, res) => res.once('finish', () => statuses.push(res.statusCode)));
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
          const socket = await guest.websocket('/ws/v1');
          const receive = async () => JSON.parse(await socket.receive());
          while ((await receive()).type !== 'ready') {}
          socket.send(JSON.stringify({ request: 1, command: {
            type: 'message', text: `@${worker}: summarize the task`,
          } }));
          let reply;
          do {
            reply = await receive();
            assert.notEqual(reply.type, 'error');
          } while (reply.type !== 'projection' || reply.kind !== 'reply');
          await guest.sendLine('quit');
          const lines = await guest.serialMatching(/^m4 demo \{/);
          const trace = lines.map(line => JSON.parse(line.slice(8)));
          const roles = trace.filter(r => r.kind === 'model').map(r => r.role);
          console.log(JSON.stringify({ statuses, roles, reply: reply.text }));
          assert.deepEqual(roles, expectedRoles);
          assert.deepEqual(statuses, expectedRoles.map((_, i) => i < script.length ? 200 : 409));
          assert.equal(trace.filter(r => r.kind === 'backlog').length, 0);
          assert.equal(requests.length, expectedRoles.length);
          assert.deepEqual(requests[1].messages.filter(m => m.role === 'tool').map(m => m.tool_call_id), ['delivery']);
          assert.deepEqual(trace.filter(r => r.kind === 'tool').map(r => r.tool), ['work.declare_delivery']);
          assert.equal(reply.text, expectedReply);
        }, { config });
      },
    }, { cwd, runner: join(cwd, 'tools/run-qemu.sh'), kernel, timeoutMs: 90000, sparse: true });
  });
}

const rejected = 'The model service rejected the request.';
await check([declare], ['worker', 'worker'], rejected);

// An empty worker answer still allows ordinary recovery. A malformed
// steward decision can be corrected and the router can assign the work.
const interrupted = [declare, { text: '' }];
const candidates = { text: JSON.stringify({ candidates: [1], environment: 'general' }) };
const choose = { text: JSON.stringify({ choice: 1, environment: 'general', reason: 'resume' }) };
await check(interrupted, ['worker', 'worker', 'steward'], rejected);
await check([...interrupted, candidates], ['worker', 'worker', 'steward', 'router'], rejected);
await check([...interrupted, { text: 'invalid' }, candidates, choose, { text: 'recovered' }],
  ['worker', 'worker', 'steward', 'steward', 'router', 'worker'], 'recovered');
