import assert from 'node:assert/strict';
import {finish, jsonLine, quote, read, region, shell, write} from './tools.mjs';

export default function* pipeline(input, env, compact) {
  const files = jsonLine(input, 'Initial /app file contents ');
  const modes = jsonLine(input, 'Original file modes ');
  const paths = Object.keys(files).map(p => '/app/' + p);
  if (compact) return yield* repairPipeline(files, modes, paths);
  for (const path of paths) yield* write(path, files[path.slice(5)]);
  yield* shell('mkdir -p /data/output && ' + Object.entries(modes)
    .map(([p, m]) => 'chmod ' + m + ' ' + quote(p)).join(' && '));
  yield* shell('cd /app && ./run_pipeline.sh', {fail: true});
  yield* shell('chmod 755 /data/output ' + paths.map(quote).join(' '));
  const process = '/app/process_data.sh';
  const original = yield* read(process);
  assert(original.includes('\r\n'), 'expected DOS line endings in the input script');
  yield* write(process, original.replaceAll('\r\n', '\n'));
  yield* finish(yield ['file_edit', ['/app/generate_report.sh', '#!/bin/nonexistent', '#!/bin/bash']]);

  // Provision writable regions. Each shell redirection truncates its file on first use.
  const outputs = ['raw_data.txt', 'processed_data.txt', 'final_report.txt'];
  for (const [i, name] of outputs.entries()) yield* region(env, 'output' + i, 4096, '/data/output/' + name);
  const output = yield* shell('cd /app && export PATH=/bin && exec ./run_pipeline.sh');
  assert.match(output, /Pipeline completed successfully!/);
  const actual = [];
  for (const name of outputs) actual.push(yield* read('/data/output/' + name));
  assert.equal(actual[0].trim(), 'test data');
  assert.equal(actual[1].trim(), 'TEST DATA');
  assert.match(actual[2], /Data summary: TEST DATA/);

  const modesText = yield* shell('stat -c %a ' + [...paths, '/data/output'].map(quote).join(' '));
  const observed = modesText.trim().split(/\s+/);
  assert.equal(observed.length, paths.length + 1);
  const bundle = {files: {}, output_dir_mode: observed.pop()};
  for (const [i, path] of paths.entries()) {
    bundle.files[path.slice(5)] = {text: yield* read(path), mode: observed[i]};
  }
  return JSON.stringify(bundle);
}

function checked(job) {
  assert.equal(job.state, 'completed', JSON.stringify(job));
  assert.equal(job.exit_code, 0, job.text);
  assert.equal(job.truncated, false);
  return job.text;
}

function* repairPipeline(files, modes, paths) {
  const outputs = ['raw_data.txt', 'processed_data.txt', 'final_report.txt'].map(p => '/data/output/' + p);
  const writes = [...paths.map(p => [p, files[p.slice(5)]]), ...outputs.map(p => [p, ''])];
  const created = yield {calls: writes.map(args => ['file_write', args])};
  created.forEach(checked);
  const chmod = Object.entries(modes).map(([p, mode]) => 'chmod ' + mode + ' ' + quote(p));
  yield* shell(['mkdir -p /data/output', ...chmod, 'cd /app',
    'if ./run_pipeline.sh; then exit 1; fi', 'chmod 755 /data/output ' + paths.map(quote).join(' ')].join(' && '), {closedPaths:true});
  const process = files['process_data.sh'];
  assert(process.includes('\r\n'));
  const fixed = yield {calls: [
    ['file_edit', ['/app/process_data.sh', process, process.replaceAll('\r\n', '\n')]],
    ['file_edit', ['/app/generate_report.sh', '#!/bin/nonexistent', '#!/bin/bash']],
  ]};
  fixed.forEach(checked);
  const marker = '\n__pipeline_check__\n';
  const checks = [...outputs.map(p => 'cat ' + quote(p)), 'stat -c %a ' + [...paths, '/data/output'].map(quote).join(' ')];
  const output = yield* shell(['cd /app', 'export PATH=/bin', './run_pipeline.sh',
    ...checks.flatMap(c => ['printf ' + quote(marker), c])].join(' && '), {closedPaths:true});
  const [run, raw, processed, report, observed] = output.split(marker);
  assert.match(run, /Pipeline completed successfully!/);
  assert.equal(raw.trim(), 'test data');
  assert.equal(processed.trim(), 'TEST DATA');
  assert.match(report, /Data summary: TEST DATA/);
  const permissions = observed.trim().split(/\s+/);
  assert.equal(permissions.length, paths.length + 1);
  const contents = yield {calls: paths.map(path => ['file_read', [path]])};
  return JSON.stringify({files: Object.fromEntries(paths.map((path, i) =>
    [path.slice(5), {text: checked(contents[i]), mode: permissions[i]}])), output_dir_mode: permissions.at(-1)});
}
