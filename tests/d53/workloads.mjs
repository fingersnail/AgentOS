import assert from 'node:assert/strict';
import { writeFile } from 'node:fs/promises';
import { createHash } from 'node:crypto';
import { createServer } from 'node:net';
import { once } from 'node:events';
import { inspectTransfer } from './transfer.mjs';
import { withGuestModel } from '../guest-model.mjs';
import { join } from 'node:path';
import { ScenarioSkipped } from '../qemu.mjs';
import { gatewayCases } from '../d52/web.mjs';

export function reused(name) {
  const source = gatewayCases.find(scenario => scenario.name === name);
  assert(source, 'unknown test workload ' + name);
  return { ...source, async runSequence(boot, options) {
    let observe;
    await source.runSequence((phase, run, args) => boot(phase, guest => {
      observe = guest.observe;
      return run(guest);
    }, args), options);
    observe('d53 checked ' + name);
  } };
}

export function nativeScenario(mode, spec) {
  const singleBootSetting = spec.dropEvery ? 'netstack.drop_every=' + spec.dropEvery : undefined;
  return { guestProbes: true, singleBootSetting, kernelFeatures: spec.heapTrace ? 'paging-trace' : undefined,
    network: Boolean(spec.model || spec.echo), scratchDisk: Boolean(spec.echo), programFiles: true, smp: 8, memoryMiB: spec.memoryMiB ?? 1024,
    diskMiB: spec.diskMiB ?? 128, timeoutSeconds: spec.timeoutSeconds ?? 120,
    async runSequence(boot, { directory, kernel }) {
      const file = join(directory, 'd53-workload');
      const configFile = join(directory, 'd53.cfg');
      const settings = singleBootSetting ?? ('OBJECT_COUNTERS=1' + (spec.heapTrace ? '\nBASE_HEAP_TRACE=1' : ''));
      await writeFile(configFile, settings + '\n');
      async function phase(label, config = configFile, inputs = {}) {
        await writeFile(file, label);
        await boot('test-d53', async guest => {
          if (mode === 'transfer-bytes') await inspectTransfer(kernel, guest);
          if (spec.model) {
            const line = await guest.expectLine(/^d53 delta [a-f0-9]{64}$/);
            guest.observe(line);
            assert.equal(line.slice(10), expectedDelta());
          }
          const row = await guest.expectLine(/^(?:d53 ok |unknown scenario)/,
            { reportMatch: false });
          if (row.includes('unknown scenario')) throw new ScenarioSkipped('前提未满足，所选 ELF 缺 test-d53');
          assert.equal(row, 'd53 ok ' + label);
          guest.observe('d53 checked ' + mode);
        }, { config, files: { 'test-d53': file, ...inputs } });
      }
      if (spec.echo) {
        const peers = new Set();
        const echo = createServer(peer => {
          peers.add(peer);
          peer.once('close', () => peers.delete(peer));
          peer.on('error', () => peer.destroy());
          peer.pipe(peer);
        });
        echo.listen(0, '127.0.0.1');
        await once(echo, 'listening');
        try {
          const port = join(directory, 'echo-port');
          await writeFile(port, String(echo.address().port));
          await phase('net-block', configFile, { 'echo-port': port });
        } finally {
          for (const peer of peers) peer.destroy();
          await new Promise(resolve => echo.close(resolve));
        }
      } else if (spec.model) {
        await withGuestModel([{ text:deltaText, usage:{prompt_tokens:7, completion_tokens:3} }], async (requests, port) => {
          const config = join(directory, 'd53-model.cfg');
          await writeFile(config, 'MODEL_NAME=mock\nMODEL_BASE_URL=http://10.0.2.2:' + port + '/v1\n');
          await phase(mode, config);
          assert.equal(requests.length, 1);
        });
      } else await phase(mode);
    } };
}

const deltaText = ['first ', '中', ' done'];

function expectedDelta() {
  const digest = createHash('sha256');
  for (const text of deltaText) {
    const bytes = Buffer.from(text);
    const length = Buffer.alloc(8);
    length.writeBigUInt64LE(BigInt(bytes.length));
    digest.update('T').update(length).update(bytes);
  }
  digest.update('F');
  for (const n of [7, 0, 3]) {
    const value = Buffer.alloc(8);
    value.writeBigUInt64LE(BigInt(n));
    digest.update(value);
  }
  return digest.digest('hex');
}
