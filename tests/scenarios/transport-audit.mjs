import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { promisify } from 'node:util';

export const paths = ['tests/transport_audit.py', 'tests/q1', 'tests/baselines', 'tools', 'components/net/src/host.rs'];

export async function runHost({cwd, signal, observe}) {
  const {stdout} = await promisify(execFile)('python3', ['-B', 'tests/transport_audit.py', '--json'], {cwd, signal});
  const data = JSON.parse(stdout);
  assert(data.endpoints.some(r => r.path === 'tests/mock-model.mjs' && r.accepted !== '—'),
    'audit did not examine the mock model listener');
  const detail = path => {
    const row = data.endpoints.find(r => r.path === path);
    return path + ' (' + row.accepted + ', ' + row.location + ')';
  };
  for (const path of [...data.enabled, ...data.unverified]) observe?.('transport-audit', 'checked', detail(path));
  assert.deepEqual(data.enabled.map(detail), [], 'expected TCP_NODELAY on each accepted TCP socket');
  console.log('接受端已审计，待核实 ' + data.unverified.length + ' 项。' + data.unverified.map(detail).join(', '));
}
