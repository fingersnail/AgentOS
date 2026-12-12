import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { createHash } from 'node:crypto';
import { open, access, mkdtemp, rm, stat } from 'node:fs/promises';
import { createServer } from 'node:net';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';
import { runScenario } from './qemu.mjs';
import * as echo from './scenarios/echo.mjs';

const cwd = fileURLToPath(new URL('../', import.meta.url));
const runner = fileURLToPath(new URL('./fixtures/qemu.mjs', import.meta.url));
const options = { runner, cwd, timeoutMs: 5000 };

async function availablePort(port = 0) {
  const server = createServer();
  await new Promise((resolve, reject) => {
    server.once('error', reject);
    server.listen(port, '127.0.0.1', resolve);
  });
  const actual = server.address().port;
  await new Promise(resolve => server.close(resolve));
  return actual;
}

test('automatic gateway binds its monitor with a long TMPDIR', async t => {
  const scratch = await mkdtemp(join(tmpdir(), 'agent-os-' + 'x'.repeat(105)));
  const previous = process.env.TMPDIR;
  t.after(async () => {
    if (previous === undefined) delete process.env.TMPDIR;
    else process.env.TMPDIR = previous;
    await rm(scratch, { recursive: true, force: true });
  });
  process.env.TMPDIR = scratch;
  const result = await runScenario('gateway-socket', { network: true, async run(guest) {
    return JSON.parse(await guest.expectLine(/^\{/));
  } }, options);
  assert.equal(result.bound, true);
  await assert.rejects(access(dirname(result.path)), { code: 'ENOENT' });
});

test('resolving a forwarded port works before a service is listening', async () => {
  const hostPort = await availablePort();
  await runScenario('echo', { network: true, async run(guest) {
    assert.equal(await guest.resolveGateway(), hostPort);
    await echo.run(guest);
  } }, { ...options, hostPort });
});

test('duplex serial plus host HTTP and WebSocket through the selected port', async () => {
  const hostPort = await availablePort();
  await runScenario('duplex', { network: true, async run(guest) {
    await guest.expectLine('ready');
    await guest.sendLine('中文');
    assert.equal(await guest.expectLine(/^reply /), 'reply 中文');
    const response = await guest.http('/json/list');
    assert.equal(response.status, 200);
    const [endpoint] = await response.json();
    const url = new URL(endpoint.webSocketDebuggerUrl);
    assert.equal(url.port, String(hostPort));
    const ws = await guest.websocket(url.pathname);
    ws.send(JSON.stringify({ id: 31, method: 'Schema.getDomains' }));
    const reply = JSON.parse(await ws.receive());
    assert.equal(reply.id, 31);
    assert(reply.result.domains.length > 0);
    ws.close();
    await guest.sendLine('done');
    await guest.expectLine('reply done');
  } }, { ...options, hostPort });
});

for (const [name, error] of [
  ['panic', /kernel panic: panic: fixture/],
  ['bad-exit', /launcher exited with 7/],
  ['stderr-only', /serial ended before smoke: ok/],
  ['marker-only', /serial ended before echo from A/],
]) {
  test(`${name} fails even with a success marker`, async () => {
    await assert.rejects(runScenario(name, echo, options), error);
  });
}

test('a timeout terminates the launcher and its unresponsive descendant', async () => {
  const hostPort = await availablePort();
  await assert.rejects(runScenario('hang', { network: true, async run(guest) {
    await guest.expectLine('ready');
    await guest.expectLine('missing');
  } }, { ...options, hostPort, timeoutMs: 1200 }), /timeout .* waiting for serial line missing/);
  assert.equal(await availablePort(hostPort), hostPort, 'descendant must release the listening port');
});

test('configured guests distinguish a panic from launcher exit without publishing serial text', async () => {
  for (const [name, expected] of [['panic', 'kernel panic'], ['bad-exit', 'launcher exited with 7']]) {
    let receipt;
    const scenario = {...echo, onBootFailure: value => { receipt = value; }};
    await assert.rejects(runScenario(name, scenario, {...options, config: 'fixture'}), error => {
      assert.ok(error.message.includes('observed ' + expected));
      assert.doesNotMatch(error.message, /panic: fixture|launcher stderr/);
      return true;
    });
    assert.equal(receipt.observed, expected);
    assert.equal(receipt.qemu_status, null);
  }
});

test('configured guest reports the source fingerprint and a split allocation failure', async () => {
  let receipt;
  const scenario = {...echo, onBootFailure: value => { receipt = value; }};
  await assert.rejects(runScenario('panic-allocation', scenario, {...options, config: 'fixture'}), /observed kernel panic/);
  assert.deepEqual(receipt.panic_site, {kind: 'rust_panic', line: 477, column: 12,
    file_sha256: createHash('sha256').update('library/alloc/src/alloc.rs').digest('hex')});
  assert.equal(receipt.failed_allocation_bytes, 32768);
  assert.doesNotMatch(JSON.stringify(receipt), /private|alloc\.rs/);
});

test('scenario CLI selects echo, matches split serial writes and reports its result', async () => {
  const exec = promisify(execFile);
  const { stdout } = await exec(process.execPath, ['tests/run-scenarios.mjs', '--runner', runner, 'echo'], { cwd });
  assert.match(stdout, /^PASS echo$/m);
  assert.match(stdout, /1 passed, 0 failed, 0 unrun/);
  await assert.rejects(exec(process.execPath, ['tests/run-scenarios.mjs', 'absent'], { cwd }),
    error => error.code === 1 && error.stderr.includes('unknown scenario: absent'));
});

async function diskEvidence(guest) {
  return JSON.parse(await guest.expectLine(/^\{/));
}

test('each boot gets empty, distinct system and scratch disks on the selected medium', async () => {
  const paths = await runScenario('two-disks', { scratchDisk: true, async runSequence(boot, { storage }) {
    assert.equal(storage.filesystem, 'tmpfs');
    const paths = [];
    for (let phase = 0; phase < 2; phase++) {
      const args = await boot('disk-arguments', diskEvidence);
      for (const path of [args.disk, args.scratch]) {
        const statImage = await stat(path);
        assert.equal(statImage.dev, (await stat(storage.directory)).dev);
        assert(statImage.blocks * 512 >= statImage.size);
        const image = await open(path, 'r+');
        try {
          const first = Buffer.alloc(1);
          assert.equal((await image.read(first, 0, 1, 0)).bytesRead, 1);
          assert.equal(first[0], 0);
          await image.write(Buffer.from([23]), 0, 1, 0);
        } finally { await image.close(); }
        paths.push(path);
      }
    }
    return paths;
  } }, { ...options, medium: 'tmpfs' });
  for (const path of paths) await assert.rejects(access(path), { code: 'ENOENT' });
});

test('first-phase failure cleans the disk and prevents a second boot', async () => {
  let path;
  let firstReturned = false;
  await assert.rejects(runScenario('disk', { async runSequence(boot) {
    await boot('disk-fail', async guest => { path = (await diskEvidence(guest)).disk; });
    firstReturned = true;
    await boot('disk-arguments', diskEvidence);
  } }, options), /disk-fail: launcher exited with 7/);
  assert.equal(firstReturned, false);
  assert(path);
  await assert.rejects(access(path), { code: 'ENOENT' });
});

test('the sequence deadline also covers host work between QEMU phases', async () => {
  let path;
  // Give the launcher the usual boot budget before testing the stalled host callback.
  await assert.rejects(runScenario('stalled-host', { async runSequence(boot) {
    path = (await boot('disk-arguments', diskEvidence)).disk;
    await new Promise(() => {});
  } }, options), new RegExp(`timeout after ${options.timeoutMs} ms in stalled-host`));
  assert(path, 'the boot must finish before the host hangs');
  await assert.rejects(access(path), { code: 'ENOENT' });
});
