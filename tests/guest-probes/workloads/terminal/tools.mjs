import assert from 'node:assert/strict';

export function jsonLine(input, marker) {
  const start = input.indexOf(marker);
  assert.notEqual(start, -1, 'missing prompt field ' + marker.trim());
  return JSON.parse(input.slice(start + marker.length).split('\n', 1)[0]);
}

export function* region(env, name, length, path = '') {
  yield ['env.declare', [env, name, 'region', path]];
  yield ['env.bind', [env, name, JSON.stringify({kind: 'new_region', length})]];
}

export function* finish(job, {create, fail = false} = {}) {
  while (job.state === 'running' || job.state === 'missing') {
    if (job.state === 'missing') {
      if (create?.path === job.missing) {
        const bound = yield ['file_bind', [create.path, '', create.capacity]];
        assert.equal(bound.state, 'bound');
      } else {
        // Optional file probes receive ENOENT at the suspended syscall.
        yield ['linux.deny_path', [job.activity]];
      }
    }
    job = yield ['shell_output', [job.activity, 0, true]];
  }
  assert.equal(job.state, 'completed', JSON.stringify(job));
  if (fail) assert.notEqual(job.exit_code, 0, job.text);
  else assert.equal(job.exit_code, 0, job.text);
  assert.equal(job.truncated, false, 'expected a complete tool output');
  return job.text;
}

export function* write(path, text) {
  const job = yield ['file_write', [path, text]];
  yield* finish(job, {create: {path, capacity: Math.max(4096, Buffer.byteLength(text))}});
}

export function* read(path) {
  return yield* finish(yield ['file_read', [path]]);
}

export function* shell(command, {closedPaths = false, ...options} = {}) {
  // The deadline includes time queued behind the other guest activities.
  return yield* finish(yield ['shell_run', [command, 600000, 600000, closedPaths]], options);
}

export function quote(value) {
  return "'" + value.replaceAll("'", "'\\''") + "'";
}

export function* python(code, closed = false) {
  const prefix = 'PYTHONHOME=/usr PYTHONDONTWRITEBYTECODE=1 PYTHONHASHSEED=17 LC_ALL=C TZ=UTC0';
  return yield* shell(prefix + ' exec /usr/bin/python3 -B -S -c ' + quote(code), {closedPaths:closed});
}
