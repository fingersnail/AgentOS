import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { readFile } from 'node:fs/promises';
import { setTimeout as delay } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';
import test from 'node:test';
import { forwardPorts, loadScenarios, root, runSelected, selectScenarios } from './scenario-catalog.mjs';
import { runScenario, ScenarioSkipped } from './qemu.mjs';

const runner = fileURLToPath(new URL('./fixtures/qemu.mjs', import.meta.url));

test('the developer guide gives every registered scenario a command, a pass condition and a source reference', async () => {
  const guide = await readFile(new URL('./README.md', import.meta.url), 'utf8');
  const rows = guide.split('\n').filter(line => line.startsWith('| `node tests/run-scenarios.mjs '));
  const documented = rows.map(row => {
    const [, command, behavior, design] = row.split('|');
    assert(behavior.trim() && /\[[^\]]+·[^\]]+\]\[\w+\]/u.test(design), row);
    return command.trim().slice(1, -1).split(' ').at(-1);
  });
  const scenarios = await loadScenarios();
  assert.deepEqual(documented.sort(), scenarios.map(s => s.name).sort());
});

test('D17 lists its default suite and accepts explicit measurement and browser scenarios', async () => {
  const listing = async (...args) => (await promisify(execFile)(process.execPath,
    ['tests/run-scenarios.mjs', ...args], { cwd: root })).stdout;
  const names = ['d52-boundary', 'd53-linux-file-read', 'web-gateway', 'web-gateway-real'];
  const [defaults, full, selected] = await Promise.all([
    listing('--list'), listing('--list-all'), listing('--list', ...names),
  ]);
  const explicit = /^(?:d5[23]-|web-gateway(?:-real)? )/m;
  assert.doesNotMatch(defaults, explicit);
  assert.deepEqual(selected.trimEnd().split('\n').map(line => line.split(' ')[0]), names);
  assert.equal(full.split('\n').filter(line => !explicit.test(line)).join('\n'), defaults);
});

test('component and file selectors use directory boundaries and preserve an explicit selection', async () => {
  const catalog = await loadScenarios();
  const names = (paths, specified = []) => selectScenarios(catalog, specified, paths).map(s => s.name);
  assert.deepEqual(names(['.']), catalog.map(s => s.name));
  assert.deepEqual(names(['kernel/src/main.rs']), names(['.']));
  assert.deepEqual(names(['components/stream/src/ir.rs']), names(['./components/stream/']));
  assert(names(['components/stream']).includes('stream-example'));
  assert(!names(['components/stream']).includes('smp'));
  assert.deepEqual(names(['components/streaming']), []);
  assert.deepEqual(names(['agents/scheduler', 'tests/scenarios/boot.mjs'], ['boot', 'dispatch-smp', 'echo']),
    ['boot', 'dispatch-smp']);
  const { stdout } = await promisify(execFile)(process.execPath, ['tests/run-scenarios.mjs', '--list', '--touching',
    'components/stream', 'echo', 'fragment'], { cwd: root });
  assert.match(stdout, /^fragment .*components\/stream/m);
  assert(!stdout.includes('echo'));
});

test('protocol changes select the Linux, object, scheduler, model and network acceptance cases', async () => {
  const catalog = await loadScenarios();
  const examples = [
    ['components/linux/src', 'linux-shell linux-pipe linux-gnu-grep linux-gnu-sort linux-gnu-sed linux-pthreads linux-exit-group linux-mapped linux-vfs-sync'],
    ['iface/domain', 'domain-threads domain-shared-exec'],
    ['components/objstore', 'context-shared-prefix'],
    ['components/activity', 'activity-wait-target'],
    ['components/context', 'context-paged context-shared-prefix'],
    ['components/model', 'model-burst-1024 model-provider-pause model-rate-windows model-idle-pool'],
    ['docs/protocols/tcp.md', 'tcp-echo-1024 tls-echo-1024'],
    ['docs/protocols/tls.md', 'tls-echo-1024'],
  ];
  for (const [path, names] of examples) {
    const expected = names.split(' ');
    assert.deepEqual(selectScenarios(catalog, expected, [path]).map(s => s.name), expected, path);
  }
});

test('private guest endpoints can overlap within the worker limit', async () => {
  const queue = [
    { name: 'a', legacyGuestForward: true }, { name: 'b', legacyGuestForward: true },
    { name: 'c', network: true }, { name: 'd', network: true },
  ];
  const active = new Set();
  const done = [];
  let peak = 0;
  await runSelected(queue, 2, async s => {
    active.add(s);
    peak = Math.max(peak, active.size);
    await delay(5);
    active.delete(s);
    done.push(s.name);
  }, new AbortController().signal);
  assert.deepEqual(done.sort(), ['a', 'b', 'c', 'd']);
  assert.equal(peak, 2);
  assert.equal(forwardPorts(queue).size, 0);
  assert.deepEqual([...forwardPorts(queue, 18080).values()], [18080, 18081]);
  assert.throws(() => forwardPorts(queue, 65535), /not enough host ports/);
});

test('only the registry rejecting the requested optional entry becomes a skip', async () => {
  const scenario = { optionalEntry: true, run: guest => guest.expectLine('expected observation') };
  const options = { runner, cwd: root, timeoutMs: 3000 };
  await assert.rejects(runScenario('future-entry', scenario, options), ScenarioSkipped);
  for (const name of ['broken-entry', 'bad-exit', 'panic']) {
    await assert.rejects(runScenario(name, scenario, options), error => !(error instanceof ScenarioSkipped));
  }
  await assert.rejects(runScenario('future-entry', { ...scenario, optionalEntry: false }, options),
    /kernel panic/);
});

test('an absent config is skipped and a private failure exposes only the expected step', async () => {
  const args = ['tests/run-scenarios.mjs', '--runner', runner, '--config'];
  const execute = config => promisify(execFile)(process.execPath, [...args, config, 'model-real'], { cwd: root });
  const { stdout } = await execute(runner + '.absent');
  assert.match(stdout, /0 passed, 0 failed, 0 unrun, 1 skipped/);
  // The fixture ignores its config contents and emits synthetic private diagnostics on both streams.
  await assert.rejects(execute(runner), error => {
    assert.equal(error.code, 1);
    assert.match(error.stderr, /expected serial line .*model-real: usage.*observed /);
    assert.doesNotMatch(error.stdout + error.stderr, /private-fixture/);
    return true;
  });
});

test('CLI failure summary includes the runnable command and still reports successful siblings', async () => {
  const args = ['tests/run-scenarios.mjs', '--runner', runner, '--timeout', '8', 'echo', 'boot', 'sched-policy', 'model-real'];
  await assert.rejects(promisify(execFile)(process.execPath, args, { cwd: root }), error => {
    assert.equal(error.code, 1);
    assert.match(error.stdout, /PASS\s+[.\d]+\s+echo/);
    assert.match(error.stdout, /FAIL\s+[.\d]+\s+boot\s+\[QEMU\]\s+node tests\/run-scenarios\.mjs --runner .* --timeout 8 boot/);
    assert.match(error.stdout, /SKIP sched-policy \(kernel entry unavailable: sched-policy\)/);
    assert.match(error.stdout, /SKIP model-real \(model-real needs a provider configuration file/);
    assert.match(error.stdout, /1 passed, 1 failed, 0 unrun, 2 skipped/);
    return true;
  });
});
