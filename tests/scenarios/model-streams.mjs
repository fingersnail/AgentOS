import assert from 'node:assert/strict';
import { writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { withGuestModel } from '../guest-model.mjs';

export const paths = ['components/model', 'components/net', 'tests/guest-probes/src/model_wire.rs', 'tests/mock-model.mjs'];
export const guestProbes = true, programFiles = true;
export const memoryMiB = 768, diskMiB = 256, timeoutSeconds = 180;
const count = 128;

function distribution(rows, column) {
  const values = rows.map(row => row[column]).sort((a,b) => a-b);
  return {p50:values[Math.ceil(count * .5)-1], p99:values[Math.ceil(count * .99)-1], max:values.at(-1)};
}

export async function runSequence(boot, {directory}) {
  const barrier = Promise.withResolvers();
  const seen = new Set();
  const rows = [];
  const respond = body => {
    const prompt = body.messages.find(m => m.role === 'user')?.content;
    const id = Number(/^stream (\d+)$/.exec(prompt)?.[1]);
    assert(Number.isInteger(id) && id >= 0 && id < count, 'numbered stream: ' + prompt);
    assert(!seen.has(id), 'duplicate stream ' + id);
    seen.add(id);
    if (seen.size === count) barrier.resolve();
    return {text:'reply ' + id};
  };
  try {
    await withGuestModel(respond, async (_, port) => {
      const config = join(directory, 'streams.cfg');
      await writeFile(config, 'MODEL_BASE_URL=http://10.0.2.2:' + port + '/v1\nMODEL_NAME=mock\n' +
        'agentos.model_io=1\nMODEL_QUEUE_LIMIT=128\nMODEL_IN_FLIGHT=128\nMODEL_IDLE_LIMIT=128\nMODEL_TIMEOUT_MS=150000\n');
      await boot('test-model-streams', async guest => {
        try {
          for (let i = 0; i < count; i++) {
            const line = await guest.expectLine(/^stream \d+ \d+ \d+$/, {reportMatch:false});
            rows.push(line.split(' ').slice(1).map(Number));
          }
          rows.sort((a,b) => a[0]-b[0]);
          assert.deepEqual(rows.map(row => row[0]), Array.from({length:count}, (_,i) => i));
          assert(rows.every(([,caller,elapsed]) => Number.isSafeInteger(caller) && caller >= 0 &&
            Number.isSafeInteger(elapsed) && elapsed >= caller));
          const shared = await guest.expectLine(/^shared poll ns \d+$/);
          await guest.expectLine('test-model-streams: ok');
          guest.observe(JSON.stringify({caller_ns:distribution(rows,1), elapsed_ns:distribution(rows,2),
            shared_poll_ns:Number(shared.split(' ').at(-1)), samples_id_caller_elapsed_ns:rows}));
        } finally {
          guest.observe('provider arrivals before first reply ' + seen.size + '/' + count + ', guest completions ' + rows.length);
        }
      }, {config});
    }, {beforeReply:() => barrier.promise});
  } finally { barrier.resolve(); }
}
