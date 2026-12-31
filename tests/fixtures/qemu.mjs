#!/usr/bin/env node
// Host-only launcher fixture. Node's inspector supplies a real HTTP and
// WebSocket peer in the forwarding test without any npm dependencies.
import { spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { once } from 'node:events';
import { readFile, stat } from 'node:fs/promises';
import * as inspector from 'node:inspector';
import { createServer } from 'node:net';
import { createInterface } from 'node:readline';
import { parseArgs } from 'node:util';

const { values } = parseArgs({ options: {
  scenario: { type: 'string' }, kernel: { type: 'string' }, 'host-port': { type: 'string' },
  'no-forward': { type: 'boolean' }, timeout: { type: 'string' },
  disk: { type: 'string' }, 'scratch-disk': { type: 'string' }, smp: { type: 'string' }, config: { type: 'string' },
  file: { type: 'string', multiple: true }, help: { type: 'boolean' },
} });
if (values.help) { console.log('--disk FILE --scratch-disk FILE --file NAME=PATH'); process.exit(0); }
const port = Number(values['host-port']);
switch (values.scenario) {
  case 'gateway-socket': {
    const path = process.env.SCENARIO_GATEWAY_QMP;
    const monitor = createServer().listen(path);
    await once(monitor, 'listening');
    try {
      console.log(JSON.stringify({ path, bound: (await stat(path)).isSocket() }));
    } finally {
      monitor.close();
    }
    break;
  }
  case 'linux-hello': {
    const [file] = values.file;
    if (!file.startsWith('program=') || await readFile(values.config, 'utf8') !== 'PROGRAM_ARGV=linux-hello\n') {
      throw new Error('expected program file and argv config');
    }
    const sha256 = createHash('sha256').update(await readFile(file.slice('program='.length))).digest('hex');
    console.log('linux-hello: ' + JSON.stringify({ program_sha256: sha256, exit_code: 0, ring: 3,
      agent: 'agent_' + '1'.repeat(32), activity: 'activity_' + '2'.repeat(32), stdout: 'hello from static ELF\n' }));
    console.log('linux-hello: ok');
    break;
  }
  case 'disk-arguments':
    console.log(JSON.stringify({ disk: values.disk, scratch: values['scratch-disk'] }));
    break;
  case 'model-real':
    console.log('model-real: reply private-fixture-output');
    console.error('private-fixture-diagnostic');
    console.log('model-real: usage invalid');
    break;
  case 'future-entry':
  case 'sched-policy':
  case 'broken-entry':
    console.log('panic: panicked at base/assembly/src/lib.rs:47:32:');
    console.log('unknown scenario: ' + (values.scenario === 'broken-entry' ? 'another-entry' : values.scenario));
    process.exitCode = 1;
    break;
  case 'disk-fail':
    console.log(JSON.stringify({ disk: values.disk }));
    process.exitCode = 7;
    break;
  case 'echo':
    process.stdout.write('agent-os: x86_64 scenario=echo\r\necho from A\r\nsmoke: ');
    setImmediate(() => process.stdout.write('ok\r\n'));
    break;
  case 'duplex': {
    inspector.open(port, '127.0.0.1');
    const input = createInterface({ input: process.stdin });
    input.on('line', line => {
      if (line === 'done') {
        // Model isa-debug-exit once the final serial write has drained.
        process.stdout.write('reply done\n', () => process.exit(0));
      } else console.log('reply ' + line);
    });
    console.log('ready');
    break;
  }
  case 'panic':
    console.log('agent-os: x86_64 scenario=echo\necho from A\nsmoke: ok');
    setImmediate(() => console.log('panic: fixture'));
    break;
  case 'panic-allocation':
    console.log('agent-os: x86_64 scenario=echo\necho from A\nsmoke: ok');
    console.log('panic: panicked at /private/build/library/alloc/src/alloc.rs:477:12:');
    setTimeout(() => console.log('memory allocation of 32768 bytes failed'), 15);
    break;
  case 'bad-exit':
    console.log('agent-os: x86_64 scenario=echo\necho from A\nsmoke: ok');
    process.exitCode = 7;
    break;
  case 'stderr-only':
    console.log('agent-os: x86_64 scenario=echo\necho from A');
    console.error('smoke: ok');
    break;
  case 'marker-only':
    console.log('agent-os: x86_64 scenario=echo\nsmoke: ok');
    break;
  case 'hang':
    spawn(process.execPath, [import.meta.filename, '--scenario', 'linger', '--host-port', String(port)], { stdio: 'inherit' });
    break;
  case 'silent-hang':
  case 'silent-fail': {
    // A helper can still hold its listener after dropping the launcher's pipes.
    const helper = spawn(process.execPath, [import.meta.filename, '--scenario', 'linger', '--host-port', String(port)],
      { stdio: ['ignore', 'pipe', 'ignore'] });
    const [ready] = await once(helper.stdout, 'data');
    helper.stdout.destroy();
    helper.unref();
    process.stdout.write(ready);
    if (values.scenario === 'silent-fail') process.exitCode = 7;
    else setTimeout(() => process.exit(1), 5000);
    break;
  }
  case 'linger':
    process.on('SIGTERM', () => {});
    setTimeout(() => process.exit(1), 5000).unref();
    createServer({ noDelay: true }).listen(port, '127.0.0.1', () => console.log('ready'));
    break;
  default:
    throw new Error('unknown fixture ' + values.scenario);
}
