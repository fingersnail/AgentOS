import assert from 'node:assert/strict';
import { mkdtemp, readFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { d53Scenarios } from './d53/scenarios.mjs';
import { ScenarioSkipped } from './qemu.mjs';

async function networkTrial(name, counters) {
  const scenario = d53Scenarios.find(s => s.name === 'd53-' + name);
  const directory = await mkdtemp(join(tmpdir(), 'd53-network-'));
  try {
    await scenario.runSequence(async (entry, drive, args) => {
      assert.equal(entry, 'test-d53');
      assert.equal(await readFile(args.files['test-d53'], 'utf8'), 'net-block');
      const config = await readFile(args.config, 'utf8');
      assert.equal(config, name === 'net-block-loss' ? 'netstack.drop_every=50\n' : 'OBJECT_COUNTERS=1\n');
      const observed = [];
      await drive({
        observe: line => observed.push(line),
        async expectLine() {
          for (const [key, values] of Object.entries(counters)) {
            for (const n of [].concat(values)) args.onUart(Buffer.from(`d53 value ${key} ${n}\n`));
          }
          return 'd53 ok net-block';
        },
      });
      assert(observed.includes('d53 checked ' + name));
    }, {directory});
  } finally {
    await rm(directory, {recursive: true, force: true});
  }
}

test('lossless echo accepts a measured zero retransmissions', async () => {
  await networkTrial('net-block', {
    block_pairs: 16, read_ready_calls: 16, echo_bytes: 1048576, completion_wakes: 16,
    data_segments: 16, acks: 16, read_waiters: 16, retransmissions: 0,
    rtt_ns: Array(16).fill(1), delayed_acks: 1,
  });
});

test('lossy echo requires observed drops and retransmissions', async () => {
  const measured = {block_pairs: 16, echo_bytes: 1048576, retransmissions: 2};
  await networkTrial('net-block-loss', {...measured, net_dropped: 3});
  await assert.rejects(networkTrial('net-block-loss', measured), ScenarioSkipped);
  await assert.rejects(networkTrial('net-block-loss', {...measured, net_dropped: 0}), /produced zero drops/);
  await assert.rejects(networkTrial('net-block-loss', {...measured, net_dropped: 3, retransmissions: 0}),
    /no retransmissions after a measured drop/);
});
