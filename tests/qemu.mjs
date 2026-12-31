import { execFile, spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { on, once } from 'node:events';
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { createConnection } from 'node:net';
import { tmpdir } from 'node:os';
import { delimiter, dirname, join } from 'node:path';
import { createInterface } from 'node:readline';
import { setTimeout as delay } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';
import { guestModelPort } from './guest-model.mjs';
import { beginBoot } from './boot-trace.mjs';
import { checkWaitKernel, checkWaitLine } from './m8/waits.mjs';

const netLauncher = fileURLToPath(new URL('./fixtures/scenario-net/qemu-system-x86_64', import.meta.url));

export class ScenarioSkipped extends Error {}
export class ConfiguredGuestError extends Error {}
export class GatewaySocketClosed extends Error {}

// Configured guests can print private tool arguments. Keep only enough of a
// compiler source location to match it against the measured image's sources.
function panicSite(line) {
  const standard = /^panic: panicked at (.+\.rs):(\d+):(\d+):$/.exec(line);
  const blocked = /^panic: blocking wait in NoSwitch at (.+\.rs):(\d+):(\d+), held_locks=(\d+)$/.exec(line);
  const site = standard ?? blocked;
  if (!site) return;
  const path = /(?:^|\/)((?:agents|base|components|iface|kernel|runtime|library)\/[\w./-]+\.rs)$/.exec(site[1]);
  if (!path) return;
  return {
    kind: standard ? 'rust_panic' : 'blocking_in_no_switch',
    file_sha256: createHash('sha256').update(path[1]).digest('hex'),
    line: Number(site[2]), column: Number(site[3]),
    ...(blocked && {held_locks: Number(blocked[4])}),
  };
}

async function scenarioKernel(scenario, { cwd, signal, kernelBuilds }) {
  const build = fileURLToPath(new URL('./guest-probes/build.py', import.meta.url));
  const args = ['-B', build];
  if (scenario.kernelFeatures) args.push('--features', scenario.kernelFeatures);
  const key = JSON.stringify([cwd, args]);
  if (kernelBuilds?.has(key)) return kernelBuilds.get(key);
  const pending = promisify(execFile)('python3', args, { cwd, signal })
    .then(({ stdout }) => stdout.trim());
  kernelBuilds?.set(key, pending);
  try {
    return await pending;
  } catch (error) {
    kernelBuilds?.delete(key);
    throw error;
  }
}

export async function runScenario(name, scenario, options) {
  const path = process.env.AGENT_OS_BOOT_TRACE;
  if (!path || scenario.runHost) return execute(name, scenario, options);
  const trace = beginBoot(path, options.timeoutMs);
  try {
    return await execute(name, scenario, { ...options, trace });
  } catch (error) {
    trace.fail('scenario', options.signal?.aborted ? 'cancelled' : 'scenario-error');
    throw error;
  } finally {
    trace.finish();
  }
}

async function execute(name, scenario, options) {
  if (scenario.runHost) {
    const timeout = AbortSignal.timeout(options.timeoutMs);
    const signal = options.signal ? AbortSignal.any([timeout, options.signal]) : timeout;
    return scenario.runHost({ cwd: options.cwd, kernel: options.kernel, signal, seed: options.seed, observe: options.onEvidence });
  }
  const standardLauncher = options.cwd && options.runner === join(options.cwd, 'tools/run-qemu.sh');
  const needsProbe = scenario.guestProbes ?? (standardLauncher && !['boot', 'run-program', 'web-gateway'].includes(name));
  if ((needsProbe || scenario.kernelFeatures) && !options.kernel && !process.env.AGENT_OS_KERNEL) {
    options = { ...options, kernel: await scenarioKernel(scenario, options) };
  }
  const automaticGateway = scenario.network && !options.hostPort;
  if (!scenario.runSequence && !options.medium && !options.sparse && !automaticGateway) return runBoot(name, scenario, options);
  options.signal?.throwIfAborted();
  const deadline = performance.now() + options.timeoutMs;
  const directory = await mkdtemp(join(tmpdir(), 'agent-os-scenario-'));
  const lifetime = new AbortController();
  const signal = options.signal ? AbortSignal.any([options.signal, lifetime.signal]) : lifetime.signal;
  const timer = setTimeout(() => {
    options.trace?.fail('host', 'scenario-deadline');
    lifetime.abort(new Error(`timeout after ${options.timeoutMs} ms in ${name}`));
  }, Math.max(0, deadline - performance.now()));
  let active;
  let onAbort;
  let imageDirectory;
  let gatewayDirectory;
  try {
    // The QMP listener needs a short AF_UNIX path even when TMPDIR holds a nested run archive.
    if (automaticGateway) gatewayDirectory = await mkdtemp('/tmp/agent-os-qmp-');
    const storageTool = fileURLToPath(new URL('./benchmarks/storage.py', import.meta.url));
    const location = await promisify(execFile)('python3', [storageTool, options.medium ?? 'disk'], { signal });
    const storage = JSON.parse(location.stdout);
    imageDirectory = await mkdtemp(join(storage.directory, 'agent-os-vol-'));
    let withScratch = false;
    if (scenario.scratchDisk || scenario.programFiles || options.medium) {
      const help = await promisify(execFile)(options.runner, ['--help'], { cwd: options.cwd, signal });
      const usage = help.stdout + help.stderr;
      const needed = [scenario.scratchDisk && '--scratch-disk', scenario.programFiles && '--file'].filter(Boolean);
      for (const flag of needed) {
        if (!usage.includes(flag)) throw new ScenarioSkipped('launcher option unavailable: ' + flag);
      }
      if (scenario.scratchDisk || (scenario.scratchDisk !== false && options.medium && usage.includes('--scratch-disk'))) {
        withScratch = true;
      }
    }
    const imageTool = fileURLToPath(new URL('./benchmarks/images.py', import.meta.url));
    const createImages = (system, scratch) => promisify(execFile)('python3', [imageTool, ...(options.sparse ? ['--sparse'] : []),
      String((scenario.diskMiB ?? 16) * 1024 * 1024), ...[system, scratch].filter(Boolean)], { signal });
    let imageSequence = 0;
    async function boot(phase, run, settings = {}) {
      signal.throwIfAborted();
      if (active) throw new Error('another QEMU boot is in progress');
      active = launch(phase, run, settings);
      try { return await active; }
      catch (error) {
        if (error instanceof ScenarioSkipped) throw error;
        throw new Error(`${phase}: ${error.message}`, { cause: error });
      }
      finally { active = undefined; }
    }
    async function launch(phase, run, { config = options.config, files, env, kernel = options.kernel, onUart, demoTrace = false }) {
      const timeoutMs = Math.ceil(deadline - performance.now());
      if (timeoutMs <= 0) throw new Error(`timeout before ${phase}`);
      const port = guestModelPort.getStore();
      const publicMock = port && !config && !scenario.legacyGuestForward;
      if (publicMock) {
        config = join(directory, 'model.cfg');
        await writeFile(config, `MODEL_BASE_URL=http://10.0.2.2:${port}/v1\nMODEL_NAME=mock\n`, { mode: 0o600 });
      }
      const gatewaySocket = gatewayDirectory && join(gatewayDirectory, 'gateway.qmp');
      const limit = process.env.AGENT_OS_TEST_MODEL_IN_FLIGHT;
      if (limit !== undefined && !scenario.singleBootSetting) {
        if (!/^[1-9][0-9]*$/.test(limit)) throw new Error('invalid AGENT_OS_TEST_MODEL_IN_FLIGHT');
        const base = config ? await readFile(config, 'utf8') : '';
        if (/^MODEL_IN_FLIGHT=/m.test(base)) throw new Error('two sources of MODEL_IN_FLIGHT');
        config = join(directory, 'session-model.cfg');
        await writeFile(config, base.trimEnd() + '\nMODEL_IN_FLIGHT=' + limit + '\n', { mode: 0o600 });
      }
      if (demoTrace) {
        const base = config ? await readFile(config, 'utf8') : '';
        const lines = base.split(/\r?\n/).filter(line => line && !line.startsWith('GATEWAY_TRACE='));
        config = join(directory, 'demo-trace.cfg');
        await writeFile(config, [...lines, 'GATEWAY_TRACE=1', ''].join('\n'), { mode: 0o600 });
      }
      if (gatewaySocket || scenario.legacyGuestForward) {
        const original = env?.PATH ?? process.env.PATH;
        env = { ...env, PATH: dirname(netLauncher) + delimiter + original, SCENARIO_ORIGINAL_PATH: original,
          SCENARIO_GATEWAY_QMP: gatewaySocket || '', SCENARIO_LEGACY_MOCK: scenario.legacyGuestForward ? String(port) : '' };
      }
      const observer = { 'bench-q1-trace': 'publication', 'm8-append-output': 'append',
        'm8-harness-tool': 'tool', 'm8-gateway128': 'calls' }[phase];
      const settings = [];
      if (observer) settings.push(['MODEL_OBSERVER', observer]);
      if (['bench-linux-mappings', 'bench-terminal', 'terminal-gateway-timing'].includes(phase))
        settings.push(['MEASURE_RING_CAPACITY', '32768']);
      if (['web-echo', 'model-io'].includes(phase)) settings.push(['STANDALONE_ENVIRONMENT', '1']);
      if (settings.length) {
        const base = config ? await readFile(config, 'utf8') : '';
        const extra = settings.filter(([name]) => !base.split('\n').some(line => line.startsWith(name + '=')));
        config = join(directory, 'measure-' + phase + '.cfg');
        await writeFile(config, [base.trimEnd(), ...extra.map(pair => pair.join('=')), ''].join('\n'), { mode: 0o600 });
      }
      env = { TMPDIR: directory, ...env };
      const sequence = ++imageSequence;
      const disk = join(imageDirectory, `system-${sequence}.img`);
      const scratchDisk = withScratch ? join(imageDirectory, `scratch-${sequence}.img`) : undefined;
      options.trace?.disk('disk-start');
      await createImages(disk, scratchDisk);
      options.trace?.disk('disk-ready');
      return runBoot(phase, { ...scenario, run }, { ...options, kernel, config, publicMock, files, env, gatewaySocket, disk, scratchDisk, timeoutMs, signal, onUart });
    }
    signal.throwIfAborted();
    const aborted = new Promise((_, reject) => {
      onAbort = () => reject(signal.reason);
      signal.addEventListener('abort', onAbort, { once: true });
    });
    const run = scenario.runSequence ? scenario.runSequence(boot, {
      directory, storage, signal, kernel: options.kernel ?? process.env.AGENT_OS_KERNEL,
      seed: options.seed, measureTimings: options.measureTimings,
    }) : boot(name, scenario.run);
    return await Promise.race([aborted, run]);
  } finally {
    clearTimeout(timer);
    if (onAbort) signal.removeEventListener('abort', onAbort);
    lifetime.abort();
    if (active) await Promise.allSettled([active]);
    if (gatewayDirectory) await rm(gatewayDirectory, { recursive: true, force: true });
    if (imageDirectory) await rm(imageDirectory, { recursive: true, force: true });
    await rm(directory, { recursive: true, force: true });
  }
}

// Run one foreground launcher in its own Linux process group. The deadline
// includes boot, host/guest interaction, and the launcher's successful exit.
async function runBoot(name, scenario, { runner, kernel, cwd, timeoutMs, hostPort, signal, disk, scratchDisk, config, publicMock, files, env, gatewaySocket, onEvidence, onGuestStats, onUart, trace }) {
  signal?.throwIfAborted();
  const waitReceipt = process.env.AGENT_OS_M8_WAITS;
  if (waitReceipt) await checkWaitKernel(kernel ?? process.env.AGENT_OS_KERNEL, waitReceipt);
  const args = ['--scenario', name, '--timeout', String(Math.ceil(timeoutMs / 1000))];
  if (disk) args.push('--disk', disk);
  if (scratchDisk) args.push('--scratch-disk', scratchDisk);
  if (config) args.push('--config', config);
  if (kernel) args.push('--kernel', kernel);
  for (const [key, path] of Object.entries(files ?? {})) args.push('--file', key + '=' + path);
  if (scenario.smp) args.push('--smp', String(scenario.smp));
  if (scenario.accel) args.push('--accel', scenario.accel);
  if (scenario.memoryMiB) args.push('--memory-mib', String(scenario.memoryMiB));
  if (scenario.network) args.push('--host-port', String(hostPort ?? 1)); // shim lets SLIRP bind port zero
  else args.push('--no-forward');
  if (trace) {
    if (!disk) trace.disk('disk-unknown');
    trace.event('launch', { timeout_ms: timeoutMs, launcher_timeout_s: Math.ceil(timeoutMs / 1000) });
    env = { ...env, AGENT_OS_BOOT_ID: trace.session, AGENT_OS_BOOT_TRACE: process.env.AGENT_OS_BOOT_TRACE };
  }
  const child = spawn(runner, args, { cwd, env: env && { ...process.env, ...env }, detached: true, stdio: ['pipe', 'pipe', 'pipe'] });
  onEvidence?.(name, 'launch', '');
  const stop = new AbortController();
  let interruption;
  function abort(error, observed, kind = 'host-error') {
    if (stop.signal.aborted) return;
    trace?.fail(kind === 'kernel-panic' ? 'guest' : 'host', kind);
    interruption = observed;
    stop.abort(error);
  }
  const cancelled = () => abort(signal.reason, 'host cancellation', 'cancelled');
  signal?.addEventListener('abort', cancelled, { once: true });
  let waiting = 'kernel boot';
  const timer = setTimeout(() => {
    abort(new Error(`timeout after ${timeoutMs} ms waiting for ${waiting}`), 'deadline expired', 'boot-deadline');
  }, timeoutMs);
  const failure = new Promise((_, reject) => {
    stop.signal.addEventListener('abort', () => reject(stop.signal.reason), { once: true });
  });
  let closed = false;
  let qemuStatus;
  const exited = new Promise(resolve => child.once('close', (code, termSignal) => {
    trace?.event('launcher-exit', { code, signal: termSignal, ...(termSignal && { origin: 'unknown' }) });
    closed = true;
    if (code !== 0) abort(new Error(`launcher exited with ${termSignal ?? code}, QEMU status ${qemuStatus}`),
      `launcher exited with ${termSignal ?? code}`, 'launcher-exit');
    resolve();
  }));
  child.once('error', error => abort(error, 'launcher process error', 'spawn-error'));
  child.stdin.on('error', error => abort(error, 'launcher input pipe error'));
  let serialTail = '';
  let stderrTail = '';
  if (waitReceipt || onUart || scenario.onHostStats || onGuestStats) {
    const report = createInterface({ input: child.stderr, crlfDelay: Infinity });
    report.on('line', line => {
      try {
        if (!line.startsWith('qemu-host {')) return;
        const stats = JSON.parse(line.slice(10));
        qemuStatus = stats.status;
        scenario.onHostStats?.(stats);
        onGuestStats?.(name, scenario.smp ?? 1, stats);
      }
      catch (err) { abort(err, 'invalid host accounting receipt'); }
    });
  }
  child.stderr.setEncoding('utf8').on('data', data => { stderrTail = (stderrTail + data).slice(-4096); });
  if (onUart) child.stdout.on('data', onUart);
  const serial = createInterface({ input: child.stdout, crlfDelay: Infinity });
  let pendingPanic;
  let firstSerial = true;
  serial.on('line', line => {
    if (trace && firstSerial) {
      trace.event('serial-first');
      firstSerial = false;
    }
    if (trace && line === 'webgw: ready') trace.event('webgw-ready');
    if (waitReceipt) {
      try { checkWaitLine(line); } catch (error) { abort(error, 'invalid wait receipt'); }
    }
    onEvidence?.(name, 'serial', line);
    serialTail = (serialTail + line + '\n').slice(-4096);
    if (pendingPanic) {
      if (pendingPanic.registry && line === 'unknown scenario: ' + name)
        abort(new ScenarioSkipped('kernel entry unavailable: ' + name));
      else if (pendingPanic.config && line === 'invalid boot configuration')
        abort(new ScenarioSkipped('前提未满足，所选 ELF 拒绝启动配置 ' + scenario.singleBootSetting));
      else abort(new Error('kernel panic: ' + pendingPanic.line + ' ' + line), 'kernel panic', 'kernel-panic');
    } else if (scenario.optionalEntry && /^panic: panicked at (?:.*\/)?base\/assembly\/src\/lib\.rs:\d+:\d+:$/.test(line)) {
      pendingPanic = { line, registry: true };
    } else if (scenario.singleBootSetting && /^panic: panicked at (?:.*\/)?base\/src\/fw_cfg\.rs:\d+:\d+:$/.test(line)) {
      pendingPanic = { line, config: true };
    } else if (/^(?:kernel[ :]+)?panic(?:ked at|[:!\s]|$)/i.test(line)) abort(new Error(`kernel panic: ${line}`), 'kernel panic', 'kernel-panic');
  });
  const lines = on(serial, 'line', { signal: stop.signal, close: ['close'] });
  const sockets = new Set();

  let portQuery;
  async function resolveGateway() {
    if (!scenario.network) throw new Error('set network = true for this scenario');
    if (!hostPort) {
      portQuery ??= promisify(execFile)('python3', ['-B', netLauncher, '--gateway-port', gatewaySocket], { signal: stop.signal });
      const port = Number((await portQuery).stdout.trim());
      if (!Number.isSafeInteger(port) || port <= 0) throw new Error('QEMU did not report a host port');
      hostPort = port;
    }
    return hostPort;
  }
  async function gateway(protocol, path) {
    const port = await resolveGateway();
    const base = new URL(`${protocol}://127.0.0.1:${port}`);
    const url = new URL(path, base);
    if (url.origin !== base.origin) throw new Error(`expected a path on the forwarded gateway: ${path}`);
    waiting = url.href;
    return url;
  }
  const guest = {
    disk,
    async stackPages(top, size) {
      if (!gatewaySocket) throw new ScenarioSkipped('前提未满足，载体栈检查需要 QEMU 独立监视器');
      const { stdout } = await promisify(execFile)('python3',
        ['-B', netLauncher, '--stack-pages', gatewaySocket, top, String(size)], { signal: stop.signal });
      return JSON.parse(stdout);
    },
    async vcpuThreads() {
      if (!gatewaySocket) throw new Error('private QEMU monitor unavailable');
      const { stdout } = await promisify(execFile)('python3', ['-B', netLauncher, '--vcpu-tids', gatewaySocket],
        { signal: stop.signal });
      return JSON.parse(stdout);
    },
    async serialMatching(pattern) {
      waiting = 'serial output matching ' + pattern;
      const matched = [];
      for await (const [line] of lines) if (pattern.test(line)) {
        matched.push(line);
        onEvidence?.(name, 'matched', String(pattern));
      }
      return matched;
    },
    observe(value) { onEvidence?.(name, 'checked', value); },
    async expectLine(expected, { reportMatch = true } = {}) {
      waiting = `serial line ${expected}`;
      for (;;) {
        const { value, done } = await lines.next();
        if (done) {
          trace?.fail('host', 'serial-eof');
          throw new Error(`serial ended before ${expected}`);
        }
        const [line] = value;
        if (expected instanceof RegExp ? line.match(expected) : line === expected) {
          if (reportMatch) onEvidence?.(name, 'matched', String(expected));
          return line;
        }
      }
    },
    sendLine(line) {
      waiting = 'serial input';
      return new Promise((resolve, reject) => child.stdin.write(line + '\n', err => err ? reject(err) : resolve()));
    },
    resolveGateway,
    async http(path, options = {}) {
      return fetch(await gateway('http', path), { ...options, redirect: 'manual', signal: stop.signal });
    },
    async tcp() {
      const port = await resolveGateway();
      waiting = `TCP at 127.0.0.1:${port}`;
      const socket = createConnection({ noDelay: true, host: '127.0.0.1', port, signal: stop.signal });
      socket.on('error', error => abort(error, 'gateway TCP connection error'));
      await once(socket, 'connect', { signal: stop.signal });
      return socket;
    },
    async websocket(path, {recoverable = false} = {}) {
      stop.signal.throwIfAborted();
      const socket = new WebSocket(await gateway('ws', path));
      sockets.add(socket);
      socket.addEventListener('close', () => sockets.delete(socket), { once: true });
      // Install the queue before the handshake completes: a server may send
      // its first frame before the scenario starts waiting for a message.
      const messages = on(socket, 'message', { signal: stop.signal, close: ['close', 'error'] });
      await new Promise((resolve, reject) => {
        socket.addEventListener('open', resolve, { once: true });
        socket.addEventListener('error', () => reject(new GatewaySocketClosed(`WebSocket failed on ${path}`)), { once: true });
        socket.addEventListener('close', () => reject(new GatewaySocketClosed(`WebSocket closed on ${path}`)), { once: true });
      });
      return {
        send: data => trace ? trace.send(socket, data) : socket.send(data),
        close: () => socket.close(),
        async receive() {
          waiting = `WebSocket message on ${path}`;
          try {
            const { value, done } = await messages.next();
            if (!done) return value[0].data;
          } catch (error) {
            stop.signal.throwIfAborted();
            if (!recoverable) throw error;
          }
          stop.signal.throwIfAborted();
          const error = new GatewaySocketClosed(`WebSocket closed before message on ${path}`);
          if (!recoverable) abort(error, 'gateway WebSocket closed');
          throw error;
        },
      };
    },
  };
  const graceMs = 250;
  function signalGroup(sig) {
    if (!child.pid) return false;
    if (sig) trace?.event('cleanup-send', { signal: sig, grace_ms: graceMs });
    try { process.kill(-child.pid, sig); return true; }
    catch (error) {
      if (error.code === 'ESRCH') return false;
      throw error;
    }
  }
  let failed = false;
  try {
    return await Promise.race([failure, (async () => {
      const result = await scenario.run(guest);
      waiting = 'launcher exit';
      await exited;
      if (waitReceipt && qemuStatus !== 33) throw new Error('M8 NoSwitch audit lacks a successful guest exit');
      return result;
    })()]);
  } catch (error) {
    failed = true;
    trace?.fail('host', error instanceof GatewaySocketClosed ? 'gateway-closed' : 'scenario-error');
    if (error instanceof ScenarioSkipped) throw error;
    if (config && !publicMock && !scenario.programFiles) {
      // Publish only the host's expected step and its observation of the launcher.
      // Provider-configured guests may echo private data on either stream.
      // Linux program fixtures prepare their own public PROGRAM_ARGV config.
      let observed = interruption ?? (closed ? 'launcher exited before the check completed'
        : error instanceof GatewaySocketClosed ? 'gateway WebSocket closed' : 'required observation missing or invalid');
      const receipt = {observed, launcher_closed: closed, qemu_status: Number.isInteger(qemuStatus) ? qemuStatus : null};
      if (interruption === 'kernel panic') {
        const header = serialTail.split('\n').findLast(line => /^panic: (?:panicked at |blocking wait in NoSwitch at )/.test(line));
        const site = header && panicSite(header);
        if (site) receipt.panic_site = site;
        // Rust writes the panic location and the allocation failure on separate
        // UART lines. The first line may abort the observation before the next
        // chunk arrives. Wait only on this failure path and never copy the text.
        if (site?.kind === 'rust_panic' && serialTail.endsWith(header + '\n') && !closed) {
          await once(serial, 'line', {signal: AbortSignal.timeout(200)}).catch(() => {});
        }
        const allocation = /(?:^|\n)memory allocation of (\d+) bytes failed\s*$/m.exec(serialTail);
        if (allocation && Number.isSafeInteger(Number(allocation[1]))) receipt.failed_allocation_bytes = Number(allocation[1]);
      }
      scenario.onBootFailure?.(receipt);
      if (Number.isInteger(qemuStatus)) observed += `, QEMU status ${qemuStatus}`;
      throw new ConfiguredGuestError(`expected ${waiting}, observed ${observed}`);
    }
    throw new Error([error.message, serialTail && 'serial:\n' + serialTail.trimEnd(),
      stderrTail && 'launcher stderr:\n' + stderrTail.trimEnd()].filter(Boolean).join('\n'));
  } finally {
    trace?.event('cleanup');
    clearTimeout(timer);
    signal?.removeEventListener('abort', cancelled);
    stop.abort();
    for (const socket of sockets) socket.close();
    // 'close' only covers the launcher and its pipes. Same-group helpers
    // can drop all three streams and still hold disks or listeners.
    if (!closed || (failed && signalGroup(0))) {
      signalGroup('SIGTERM');
      let timer;
      const grace = new Promise(resolve => { timer = setTimeout(resolve, graceMs); });
      await Promise.race([exited, grace]);
      if (signalGroup(0)) {
        await grace;
        if (signalGroup('SIGKILL')) {
          // Signal delivery is asynchronous. Let the kernel release the
          // helpers' descriptors before handing back the lease. Bound this
          // cleanup because init may retain zombies we cannot waitpid.
          const until = performance.now() + graceMs;
          while (signalGroup(0) && performance.now() < until) await delay(10);
        }
      } else {
        clearTimeout(timer);
      }
      await exited;
    }
    serial.close();
  }
}
