import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {pathToFileURL} from 'node:url';
import {jsonLine, quote, read, region, shell, write} from './tools.mjs';

const scripts = new Map();
function script(name) {
  if (!scripts.has(name)) scripts.set(name, readFileSync(new URL('./quality/' + name, import.meta.url), 'utf8'));
  return scripts.get(name);
}
const python = '/usr/bin/python3 -B -S';
const run = name => python + ' -c ' + quote(script(name + '.py'));
const bundle = expression => python + ' -c ' + quote('import json, os, stat\nwith open("bundle.json","w") as f: json.dump(' +
  expression + ', f, separators=(",",":"))');

const tasks = {
  'heterogeneous-dates': ['avg_temp.txt', () => run('dates')],
  'organization-json-generator': ['organization.json', () => run('organization')],
  'constraints-scheduling': ['meeting_scheduled.ics', () => run('calendar')],
  'hello-world': ['hello.txt', () => "printf '%s' 'Hello, world!' > hello.txt"],
  // The training prefix omits the leftmost part of class 1 and the test suffix
  // contains only that class. A narrower network restricts extrapolation into
  // this unobserved part of the arc. This multiple-choice recipe inspects the
  // supplied split and architecture without installing a training toolchain.
  'classifier-debug': ['answer.txt', () => [
    "/bin/busybox grep -Fq 'X[:train_size]' code.py", "/bin/busybox grep -Fq 'X[train_size:]' code.py",
    "/bin/busybox grep -Fq 'nn.Linear(32, 32)' code.py", "printf A > answer.txt"].join('\n')],
  'countdown-game': ['output.txt', () => run('countdown')],
  'aimo-airline-departures': ['bundle.json', () => python + ' airline_analysis.py\n' + bundle(
    '{name: open(name).read() for name in ("airline_analysis.py","results.txt")}')],
  'fix-permissions': ['bundle.json', () => [
    'chmod 644 process_data.sh', 'test ! -x process_data.sh', 'chmod 755 process_data.sh', './process_data.sh',
    bundle('{"text":open("process_data.sh").read(),"mode":format(stat.S_IMODE(os.stat("process_data.sh").st_mode),"03o")}')].join('\n')],
};

export const qualityNames = Object.keys(tasks);

export function recipe(name, inputs) {
  const [output, build] = tasks[name];
  const files = Object.fromEntries(Object.entries(inputs).map(([k,v]) => ['/app/' + k, v]));
  const capacities = {};
  if (name === 'aimo-airline-departures') {
    files['/app/airline_analysis.py'] = script('airline_analysis.py');
    capacities['/app/results.txt'] = 32;
  }
  const path = '/app/' + output;
  capacities[path] = name === 'organization-json-generator' ? 8192 : 4096;
  const command = ['set -e', 'cd /app', 'export PYTHONHOME=/usr PYTHONDONTWRITEBYTECODE=1 PYTHONHASHSEED=17 LC_ALL=C TZ=UTC0',
    build(), 'echo quality-ok', 'stat -c %s ' + quote(path)].join('\n');
  return {name, files, capacities, paths: [path], command, marker: 'quality-ok', report_length: true};
}

export function* qualityTask(name, input, env) {
  const spec = recipe(name, jsonLine(input, '输入文件的名称与全文如下。\n'));
  let slot = 0;
  for (const [path, text] of Object.entries(spec.files)) {
    yield* region(env, 'input' + slot++, Math.max(1, Buffer.byteLength(text)), path);
    yield* write(path, text);
  }
  for (const [path, size] of Object.entries(spec.capacities)) {
    yield* region(env, 'output' + slot++, size, path);
  }
  const status = yield* shell(spec.command);
  const answer = yield* read(spec.paths[0]);
  assert.equal(Buffer.byteLength(answer), Number(status.split('quality-ok\n').at(-1).trim()));
  return answer;
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const input = JSON.parse(readFileSync(0, 'utf8'));
  const spec = recipe(input.name, input.files);
  for (const [path, capacity] of Object.entries(spec.capacities)) spec.files[path] = '\0'.repeat(capacity);
  delete spec.capacities;
  console.log(JSON.stringify(spec));
}
