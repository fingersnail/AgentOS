import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { readFile, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';
import { ScenarioSkipped } from './qemu.mjs';

const fixture = name => fileURLToPath(new URL('./fixtures/linux/' + name, import.meta.url));
const exec = promisify(execFile);
export const kernelFeatures = 'linux-scenarios';
const commands = {
  'linux-hello': 'linux-hello',
  'linux-libc': 'linux-libc',
  // The launcher splits on spaces. sh receives one command word, "$@", and expands the
  // remaining positional arguments into the dot builtin and its script path.
  'linux-busybox': 'busybox sh -c "$@" sh . /data/applets.sh',
};

export const linuxPaths = ['components/linux', 'components/env', 'iface/domain', 'iface/environment',
  'docs/protocols/linux.md', 'docs/protocols/boot-config.md', 'tests/fixtures/linux', 'tests/linux.mjs'];

export async function buildLinux(name, directory, signal) {
  try {
    const { stdout } = await exec('python3', ['-B', fixture('build.py'), name, directory], { signal });
    return JSON.parse(stdout);
  } catch (error) {
    if (error.code === 77) throw new ScenarioSkipped(error.stderr.trim());
    if (error.code === 'ENOENT') throw new ScenarioSkipped('missing host tool python3');
    throw error;
  }
}

export function checkLinux(name, record, hash, csv) {
  assert.equal(record.program_sha256, hash, 'SHA-256 of executed program object');
  assert.equal(record.exit_code, 0, 'Linux process exit code');
  assert.equal(record.ring, 3, 'Linux privilege level');
  assert.match(record.activity, /^activity_[a-f0-9]{32}$/);
  assert.match(record.agent, /^agent_[a-f0-9]{32}$/);
  if (name === 'linux-hello') {
    assert.equal(record.stdout, 'hello from static ELF\n');
  } else if (name === 'linux-libc') {
    assert.equal(record.stdout, 'means written\n');
    assert.equal(record.files['/data/means.csv'], 'A,3\nB,6\n', 'bytes read back from the output object');
    const { wait, bound, retry } = record;
    assert.deepEqual([wait.activity, retry.activity], [record.activity, record.activity]);
    assert.deepEqual([wait.path, bound.path, retry.path], Array(3).fill('/data/ready.txt'));
    assert.equal(bound.bytes, 'ready\n');
    assert.match(wait.pc, /^(?:0x)?[a-f0-9]+$/i);
    assert.equal(retry.pc, wait.pc, 'resumed open must retry the original syscall');
    assert(Number.isInteger(retry.fd) && retry.fd >= 0, 'expected an open file descriptor on retry');
  } else {
    assert(record.stdout.startsWith(csv), 'cat must reproduce the input object, including its final newline');
    const lines = record.stdout.slice(csv.length).split('\n');
    assert.match(lines.shift() ?? '', /^\s*4\s*$/, 'wc -l on the CSV');
    assert.deepEqual(lines, ['A 3', 'B 6', ''], 'awk means for A and B');
  }
}

export function readLinuxResult(name, observed) {
  const prefix = name + ': ';
  assert.equal(observed.at(-1), prefix + 'ok', 'last Linux scenario line: ' + observed.at(-1));
  const records = observed.filter(line => line.startsWith(prefix + '{'));
  assert.equal(records.length, 1, 'expected one D18 execution record; received ' + observed.join('\n'));
  const record = JSON.parse(records[0].slice(prefix.length));
  const activityLines = observed.filter(line => line.startsWith(prefix + 'activity='));
  if (activityLines.length) {
    const wanted = prefix + 'activity=' + record.activity + ' ';
    const matched = activityLines.filter(line => line.startsWith(wanted));
    assert.equal(matched.length, 1, 'expected one Linux result for ' + record.activity);
    // Linux prints ASCII fixture output as a quoted string with escaped newlines.
    const fields = /^exit=(-?\d+) output=(\S+) stdout=("(?:[^"\\]|\\.)*") counts=/.exec(matched[0].slice(wanted.length));
    assert(fields, 'invalid Linux result: ' + matched[0]);
    const exit = Number(fields[1]), stdout = JSON.parse(fields[3]);
    if (Object.hasOwn(record, 'stdout')) assert.equal(record.stdout, stdout, 'stdout differs from output object');
    if (Object.hasOwn(record, 'exit_code')) assert.equal(record.exit_code, exit, 'conflicting process exit codes');
    return { ...record, stdout, exit_code: exit };
  }
  return record;
}

export function linuxSequence(name) {
  return async (boot, { directory, signal }) => {
    const image = await buildLinux(name, directory, signal);
    const config = join(directory, 'argv.conf');
    await writeFile(config, 'PROGRAM_ARGV=' + commands[name] + '\n', { flag: 'wx', mode: 0o600 });
    const files = { program: image.path };
    if (name !== 'linux-hello') files.input = fixture('input.csv');
    if (name === 'linux-busybox') files.script = fixture('applets.sh');
    const prefix = name + ': ';
    const observed = await boot(name, guest => guest.serialMatching(new RegExp('^' + prefix)), { config, files });
    const csv = files.input ? await readFile(files.input, 'utf8') : undefined;
    checkLinux(name, readLinuxResult(name, observed), image.sha256, csv);
  };
}
