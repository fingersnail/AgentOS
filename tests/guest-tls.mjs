import { spawn } from 'node:child_process';
import { join } from 'node:path';
import { createInterface } from 'node:readline';
import { fileURLToPath } from 'node:url';

// Only the readiness line crosses this boundary. fw_cfg contents and helper
// diagnostics can contain private settings, including on an unsuccessful run.
async function withService(args, ready, signal, run) {
  signal.throwIfAborted();
  const child = spawn('python3', ['-B', ...args], { stdio: ['pipe', 'pipe', 'ignore'] });
  const closed = new Promise(resolve => child.once('close', resolve));
  let force;
  const terminate = () => {
    if (force) return;
    child.stdin.end();
    child.kill('SIGINT');
    force = setTimeout(() => child.kill('SIGKILL'), 1000);
  };
  signal.addEventListener('abort', terminate, { once: true });
  const lines = createInterface({ input: child.stdout });
  try {
    const started = new Promise((resolve, reject) => {
      child.once('error', reject);
      child.once('close', () => reject(new Error('TLS fixture exited before becoming ready (requires Python cryptography)')));
      lines.on('line', line => { const match = ready.exec(line); if (match) resolve(match); });
    });
    return await run(await started);
  } finally {
    signal.removeEventListener('abort', terminate);
    lines.close();
    terminate();
    await closed;
    clearTimeout(force);
  }
}

export function withClientConfig({ directory, signal }, run) {
  const config = join(directory, 'boot.conf');
  const helper = fileURLToPath(new URL('./fixtures/tls-client-config.py', import.meta.url));
  return withService([helper, config], /^ready (\d+)$/, signal, match => run(config, Number(match[1])));
}

export function withEchoConfig({ directory, signal }, transport, run) {
  const config = join(directory, 'echo.cfg');
  const helper = fileURLToPath(new URL('./fixtures/connection-echo.py', import.meta.url));
  return withService([helper, config, transport], /^echo ready$/, signal, () => run(config));
}

export function withProxy({ directory, signal }, upstream, run) {
  const config = join(directory, 'boot.conf');
  const helper = fileURLToPath(new URL('../tools/tls-proxy.py', import.meta.url));
  return withService([helper, 'serve', '--upstream-port', String(upstream), '--config-out', config],
    /^tls-proxy: listening=127\.0\.0\.1:\d+ upstream=127\.0\.0\.1:\d+$/, signal, () => run(config));
}
