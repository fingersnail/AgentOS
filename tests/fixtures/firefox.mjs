import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { ScenarioSkipped } from '../qemu.mjs';

const driver = fileURLToPath(new URL('./demo-browser.py', import.meta.url));

export function firefox(args, signal) {
  signal.throwIfAborted();
  const child = spawn('python3', ['-B', driver, ...args], { detached: true, stdio: ['ignore', 'pipe', 'pipe'] });
  const stop = () => { try { process.kill(-child.pid, 'SIGKILL'); } catch (error) { if (error.code !== 'ESRCH') throw error; } };
  signal.addEventListener('abort', stop, { once: true });
  let out = '', err = '';
  child.stdout.on('data', b => { out += b; });
  child.stderr.on('data', b => { err = (err + b).slice(-2048); });
  return new Promise((resolve, reject) => {
    child.once('error', reject);
    child.once('close', code => {
      signal.removeEventListener('abort', stop);
      if (code === 77) reject(new ScenarioSkipped(err.trim()));
      else if (code !== 0) reject(new Error('Firefox browser check failed: ' + err));
      else resolve(out);
    });
  });
}

export async function gatewayReplies(guest, exchanges, signal) {
  await guest.expectLine('webgw: ready');
  const home = await guest.http('/');
  assert.equal(home.status, 200);
  const visible = JSON.parse(await firefox([home.url, '-', JSON.stringify({ exchanges })], signal));
  assert.equal(visible.rows.length, exchanges.length);
  assert.equal(new Set(visible.rows.map(row => row.message)).size, exchanges.length,
    'replies shared an original message');
  for (const [index, row] of visible.rows.entries()) {
    assert.match(row.message, /^message_[a-f0-9]{32}$/);
    assert.equal(row.reply, exchanges[index].reply);
  }
  return visible;
}
