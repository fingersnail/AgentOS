import { execFile } from 'node:child_process';
import { renameSync, writeFileSync } from 'node:fs';
import { dirname } from 'node:path';
import { promisify } from 'node:util';

const execute = promisify(execFile);
const counts = new Set(['agents', 'n', 'fanout', 'wakes', 'false_wakes', 'missed_wakes', 'duplicate_wakes',
  'excess_wakes', 'completed', 'admitted', 'rejected', 'published', 'output_tokens', 'requests_sent',
  'sleeping', 'samples', 'segments', 'code_missing', 'environment_missing', 'rebinds', 'shell_calls', 'file_calls']);

// Only retain fields whose values the workload fixes. Times, object IDs, guest
// text, and the vCPU which won a scheduling race vary between equivalent runs.
export function observation(line) {
  if (/^[\w.-]+: (?:ok|ready)$/.test(line)) return line;
  const linux = /^(linux-[\w-]+): exit=(-?\d+) output=\S+ stdout=("(?:[^"\\]|\\.)*") counts=/.exec(line);
  if (linux) return linux[1] + ' exit=' + linux[2] + ' stdout=' + linux[3];
  const record = /^(m5 (?:record|end)|m[234] [\w.-]+|model-load result|context-scale) (\{.*\})$/.exec(line);
  if (!record) return;
  let row;
  try { row = JSON.parse(record[2]); } catch { return; }
  const fields = [];
  for (const key of ['kind', 'tool']) {
    if (typeof row[key] === 'string' && /^[\w.-]{1,64}$/.test(row[key])) fields.push(key + '=' + row[key]);
  }
  if (typeof row.success === 'boolean') fields.push('success=' + row.success);
  for (const key of counts) if (Number.isSafeInteger(row[key])) fields.push(key + '=' + row[key]);
  if (fields.length || record[1] === 'm5 end') return [record[1], ...fields].join(' ');
}

export function failureClass(error) {
  const first = String(error.message).split('\n')[0];
  if (/timeout|timed out|aborted/i.test(first)) return 'timeout or abort';
  if (/panic/.test(first)) return first.match(/panic.*?([\w/.-]+\.rs:\d+)/)?.[1] ?? 'guest panic';
  if (error.code === 'ERR_ASSERTION') return 'assertion: ' + first.replace(/\d+/g, '#').slice(0, 120);
  return first.replace(/\/tmp\/[\w./-]+/g, '<tmp>').replace(/\b[0-9a-f]{12,}\b/gi, '<id>')
    .replace(/\d+/g, '#').slice(0, 160);
}

export async function hostSnapshot(cwd, reportPath) {
  // Use the same PSI and fdatasync sampler as the benchmarks. An unavailable
  // observation must not change the outcome of the scenario being observed.
  try {
    const script = 'import json,sys;sys.path.insert(0,"tests");from benchmarks.host_state import snapshot;print(json.dumps(snapshot(sys.argv[1])))';
    const { stdout } = await execute('python3', ['-B', '-c', script, dirname(reportPath)], { cwd });
    return JSON.parse(stdout);
  } catch { return null; }
}

export function writeReport(path, selected, results) {
  const cases = Object.fromEntries(selected.map(({ name }) => [name, results.get(name) || { status: 'UNRUN' }]));
  writeFileSync(path + '.tmp', JSON.stringify({ schema: 1, cases }, (_, value) => typeof value === 'bigint' ? value.toString() : value) + '\n');
  renameSync(path + '.tmp', path);
}
