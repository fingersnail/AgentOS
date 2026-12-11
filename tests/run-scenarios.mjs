import { statSync } from 'node:fs';
import { resolve } from 'node:path';
import { parseArgs } from 'node:util';
import { writeTimingTable } from './demo-timing.mjs';
import { ConfiguredGuestError, runScenario, ScenarioSkipped } from './qemu.mjs';
import { forwardPorts, loadScenarios, root, runSelected, selectScenarios } from './scenario-catalog.mjs';
import { sampleSeeds } from './smp-scenarios.mjs';
import { failureClass, hostSnapshot, observation, writeReport } from './scenario-report.mjs';

const help = 'node tests/run-scenarios.mjs [--list | --list-all] [--touching PATH ...] [--jobs N] [--runner PATH] [--kernel ELF] [--timeout SECONDS] [--seeds N,N,...] [--host-port PORT] [--config FILE] [--timings FILE] [--report FILE] [--sparse] [--medium disk|tmpfs] [NAME ...]';
const defaultRunner = resolve(root, 'tools/run-qemu.sh');

function quote(arg) {
  return /^[\w./-]+$/.test(arg) ? arg : "'" + arg.replaceAll("'", "'\\''") + "'";
}

function repro(name, runner, seconds, port, config, timingPath, sparse, medium, kernel, seeds) {
  const args = ['node', 'tests/run-scenarios.mjs'];
  if (runner !== defaultRunner) args.push('--runner', runner);
  if (kernel) args.push('--kernel', kernel);
  if (seconds !== '60') args.push('--timeout', seconds);
  if (port) args.push('--host-port', String(port));
  if (config) args.push('--config', config);
  if (timingPath) args.push('--timings', timingPath);
  if (sparse) args.push('--sparse');
  if (medium) args.push('--medium', medium);
  if (seeds) args.push('--seeds', seeds.join(','));
  const command = [...args, name].map(quote).join(' ');
  if (name === 'q2-trace-wakes' && process.env.Q1_WAKE_TRACE)
    return 'Q1_WAKE_TRACE=' + quote(resolve(process.env.Q1_WAKE_TRACE)) + ' Q1_WAKE_RESULTS="$(mktemp -d)" ' + command;
  return command;
}

async function main() {
  const startedSuite = performance.now();
  const { values, positionals } = parseArgs({ allowPositionals: true, options: {
    list: { type: 'boolean' }, 'list-all': { type: 'boolean' }, help: { type: 'boolean' }, runner: { type: 'string', default: defaultRunner }, kernel: { type: 'string' },
    timeout: { type: 'string' }, 'host-port': { type: 'string' }, seeds: { type: 'string' },
    touching: { type: 'string', multiple: true, default: [] }, jobs: { type: 'string', default: '3' },
    config: { type: 'string' }, timings: { type: 'string' }, report: { type: 'string' },
    sparse: { type: 'boolean' }, medium: { type: 'string' },
  } });
  if (values.help) { console.log(help); return; }
  if (values.medium !== undefined && !['disk', 'tmpfs'].includes(values.medium)) throw new Error('invalid --medium');
  const matching = selectScenarios(await loadScenarios(), positionals, values.touching);
  const selected = positionals.length || values['list-all'] ? matching : matching.filter(s => !s.explicitOnly);
  if (!selected.length) { console.log('No matching scenarios'); return; }
  if (values.list || values['list-all']) {
    for (const s of selected) console.log(s.name + '  ' + s.paths.join(' ') + (s.runHost ? '  [host]' : '  [QEMU]'));
    return;
  }
  const timingPath = values.timings === undefined ? undefined : resolve(values.timings);
  const reportPath = values.report && resolve(values.report);
  const measured = selected.filter(s => s.timings);
  if (timingPath && !measured.length) throw new Error('--timings requires m4-demo or m4-browser in the selection');
  const timeoutMs = Number(values.timeout ?? 60) * 1000;
  const hostPort = values['host-port'] === undefined ? undefined : Number(values['host-port']);
  const jobs = Number(values.jobs);
  if (!Number.isSafeInteger(timeoutMs) || timeoutMs <= 0 || timeoutMs > 2147483647) throw new Error('invalid timeout');
  if (hostPort !== undefined && (!Number.isInteger(hostPort) || hostPort < 1 || hostPort > 65535)) throw new Error('invalid host port');
  if (!Number.isSafeInteger(jobs) || jobs < 1) throw new Error('invalid jobs');
  const ports = forwardPorts(selected, hostPort);
  const seeds = selected.some(s => s.seeded) || values.seeds !== undefined ? sampleSeeds(values.seeds) : [];
  const runner = resolve(values.runner);
  const kernel = values.kernel && resolve(values.kernel);
  if (kernel && !statSync(kernel, { throwIfNoEntry: false })?.isFile()) throw new Error('kernel ELF not found: ' + kernel);
  const stop = new AbortController();
  const interrupt = () => stop.abort(new Error('interrupted'));
  process.on('SIGINT', interrupt);
  process.on('SIGTERM', interrupt);
  const results = new Map();
  const kernelBuilds = new Map();
  try {
    await runSelected(selected, jobs, async scenario => {
      const { name } = scenario;
      const port = ports.get(name);
      const config = scenario.realModel && values.config ? resolve(values.config) : undefined;
      const measureTimings = Boolean(timingPath && scenario.timings);
      const started = performance.now();
      const trials = [];
      try {
        if (scenario.realModel && (!config || !statSync(config, { throwIfNoEntry: false })?.isFile())) {
          throw new ScenarioSkipped(`${name} needs a provider configuration file (--config FILE)`);
        }
        const options = {
          runner, kernel, kernelBuilds, cwd: root, timeoutMs: values.timeout === undefined && scenario.timeoutSeconds
            ? scenario.timeoutSeconds * 1000 : timeoutMs, hostPort: port, signal: stop.signal, config, measureTimings,
          sparse: values.sparse, medium: values.medium,
        };
        async function attempt(seed) {
          const runOptions = seed === undefined ? options : { ...options, seed };
          if (!reportPath) return runScenario(name, scenario, runOptions);
          const trial = { seed: seed ?? null, events: {}, guests: [], boots: 0, host: Boolean(scenario.runHost) };
          trials.push(trial);
          trial.before = await hostSnapshot(root, reportPath);
          const start = performance.now();
          try {
            return await runScenario(name, scenario, { ...runOptions,
              onEvidence(phase, kind, line) {
                if (kind === 'launch') { trial.boots++; return; }
                if (scenario.realModel) return;
                const value = kind === 'serial' ? observation(line) : line;
                if (!value) return;
                const id = [phase, kind, value].join(' | ');
                trial.events[id] = (trial.events[id] ?? 0) + 1;
              },
              onGuestStats(phase, cpus, stats) {
                trial.guests.push({ phase, cpus, stats: { vcpus: stats.vcpus, load1_peak: stats.load1_peak } });
              },
            });
          } catch (error) {
            trial.failure = scenario.realModel ? 'configured check failed' : failureClass(error);
            throw error;
          } finally {
            trial.seconds = (performance.now() - start) / 1000;
            trial.after = await hostSnapshot(root, reportPath);
          }
        }
        let samples;
        if (scenario.seeded) {
          const failures = [];
          for (const seed of seeds) {
            stop.signal.throwIfAborted();
            console.log(`RUN ${name} [${scenario.runHost ? 'host' : 'QEMU'}] seed=${seed}`);
            try { await attempt(seed); }
            catch (error) { failures.push(`seed=${seed}: ${error.message}`); }
          }
          if (failures.length) throw new Error(failures.join('\n'));
        } else samples = await attempt();
        console.log('PASS ' + name);
        results.set(name, { status: 'PASS', samples: measureTimings ? samples : undefined });
      } catch (error) {
        if (error instanceof ScenarioSkipped) {
          console.log(`SKIP ${name} (${error.message})`);
          results.set(name, { status: 'SKIP', detail: error.message });
        } else {
          const command = repro(name, runner, values.timeout ?? String(scenario.timeoutSeconds ?? 60), port, config, measureTimings && timingPath,
            values.sparse, values.medium, kernel, scenario.seeded && seeds);
          const detail = scenario.realModel && !(error instanceof ConfiguredGuestError)
            ? 'could not start the private provider check' : error.message;
          console.error(`FAIL ${name}\n${detail}`);
          results.set(name, { status: 'FAIL', detail: command });
        }
      }
      results.get(name).seconds = ((performance.now() - started) / 1000).toFixed(2);
      if (reportPath) {
        const row = results.get(name);
        if (scenario.timings) row.demo_trace = '记录开启';
        row.trials = trials;
        row.repro = repro(name, runner, values.timeout ?? String(scenario.timeoutSeconds ?? 60), port, config, false, values.sparse, values.medium,
          kernel, scenario.seeded && seeds);
        writeReport(reportPath, selected, results);
      }
    }, stop.signal);
  } finally {
    process.off('SIGINT', interrupt);
    process.off('SIGTERM', interrupt);
  }
  console.log('\nResult  Seconds  Scenario  Location');
  const counts = { PASS: 0, FAIL: 0, SKIP: 0, UNRUN: 0 };
  for (const { name, runHost } of selected) {
    const { status, detail, seconds } = results.get(name) ?? { status: 'UNRUN', seconds: '-' };
    counts[status]++;
    console.log(`${status.padEnd(6)}  ${seconds.padStart(7)}  ${name}  [${runHost ? 'host' : 'QEMU'}]${detail ? '  ' + detail : ''}`);
  }
  console.log(`Scenarios: ${counts.PASS} passed, ${counts.FAIL} failed, ${counts.UNRUN} unrun, ${counts.SKIP} skipped, wall ${((performance.now() - startedSuite) / 1000).toFixed(2)} s`);
  if (timingPath) {
    const completed = measured.filter(s => results.get(s.name)?.status === 'PASS');
    const finished = measured.every(s => ['PASS', 'SKIP'].includes(results.get(s.name)?.status));
    if (completed.length && finished && !stop.signal.aborted) {
      await writeTimingTable(timingPath, completed.map(s => [s.name, results.get(s.name).samples]));
      console.log('Timing CSV ' + timingPath);
    } else {
      console.log('Timing CSV unavailable because a measured scenario failed, was interrupted or all were skipped');
    }
  }
  process.exitCode = counts.FAIL || stop.signal.aborted ? 1 : 0;
}

main().catch(error => { console.error(error.message); process.exitCode = 1; });
