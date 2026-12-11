import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { readFile } from 'node:fs/promises';
import { join, relative } from 'node:path';
import { promisify } from 'node:util';
import { withGuestModel } from './guest-model.mjs';
import { objectId } from './object-id.mjs';

const execute = promisify(execFile);
const oid = value => assert.match(value, objectId);
const hash = value => assert.match(value, /^[a-f0-9]{64}$/);
const number = value => {
  assert.match(String(value), /^\d+$/);
  return BigInt(value);
};

// Each guest probe emits measurements or object reads from a controlled workload.
// Distinct probes can be implemented and selected independently.
const probes = {
  'review-03': ['runtime/install iface/program components/stream', r => {
    assert.deepEqual(r.runs.map(x => x.entry).sort(), ['builtin', 'stream']);
    for (const x of r.runs) { oid(x.activity); assert.equal(x.started_by, 'program.run'); }
    assert.equal(new Set(r.runs.map(x => x.activity)).size, 2);
    assert.deepEqual(r.runs.map(x => x.result).sort(), [21, 42]);
  }],
  'review-04': ['components/event components/env components/stream agents/matcher', r => {
    assert.deepEqual(r.deliveries.map(e => e.publisher).sort(), ['env', 'env', 'stream', 'stream']);
    for (const publisher of ['env', 'stream']) {
      const events = r.deliveries.filter(e => e.publisher === publisher);
      assert.deepEqual(events.map(e => e.decision), ['match', 'unavailable']);
      assert.deepEqual(events.map(e => e.unchecked), [false, true]);
      for (const e of events) { oid(e.event); assert.equal(e.delivered, e.event); assert.equal(e.judged_content, e.original_content); assert(e.original_content); }
      assert.notEqual(events[0].event, events[1].event);
    }
  }],
  'review-05': ['components/event components/objects runtime/agent', r => {
    for (const path of ['events', 'objects', 'agent-default']) {
      const changes = r.changes.filter(c => c.path === path);
      assert.deepEqual(changes.map(c => c.operation), ['created', 'deleted']);
      oid(changes[0].subscription);
      assert.equal(changes[0].subscription, changes[1].subscription);
      assert.deepEqual(changes.map(c => c.index_hits), [1, 0]);
    }
    assert.equal(r.changes.length, 6);
  }],
  'review-06': ['runtime/agent components/objstore components/activity', r => {
    oid(r.waiter); oid(r.other); assert.notEqual(r.waiter, r.other);
    hash(r.saved); assert.equal(r.saved, r.restored);
    assert.deepEqual(r.order, ['waiting', 'evicted', 'conflict', 'other-completed', 'resumed']);
    assert.equal(r.waiter_runs_after_restore, 1);
  }],
  'review-09': ['components/env components/objects', r => {
    assert.deepEqual(r.targets.map(x => x.kind).sort(), ['agent', 'device', 'region', 'stream']);
    for (const t of r.targets) {
      oid(t.deleted); assert.deepEqual([t.current, t.pending, t.reopened_after_reload], ['open','open','open']);
      assert.equal(t.access, 'environment.missing');
      assert.equal(t.missing_slot, t.slot); assert(Number.isSafeInteger(t.slot) && t.slot >= 0);
    }
  }],
  'review-10': ['components/env components/stream components/webgw runtime/harness', r => {
    for (const target of ['builtin', 'stream', 'agent']) {
      const all = r.calls.filter(c => c.target === target);
      assert.deepEqual(all.map(c => c.caller).sort(), ['display', 'harness', 'stream']);
      for (const c of all) {
        assert.equal(c.name, 'double'); assert.deepEqual(c.args, [21]); assert.deepEqual(c.result, [42]);
        assert.equal(c.environment, r.environment);
      }
    }
    oid(r.environment); assert.equal(r.calls.length, 9);
  }],
  'review-11': ['components/stream iface/stream', r => {
    assert.deepEqual(r.calls.map(c => c.operation), ['repair-replacement','multi-value-reply','sample-region']);
    for (const c of r.calls) { assert.match(c.tool, /^stream\./); assert(c.documented_parameters.length); }
    hash(r.replacement); assert.equal(r.resumed_fragment, r.replacement);
    assert.deepEqual(r.received_values, [21, 42]); assert.deepEqual(r.region_bytes, [17, 34, 51]);
  }],
  'review-12': ['components/stream iface/stream', r => {
    oid(r.activity); hash(r.fragment);
    assert.deepEqual(r.stops.map(s => s.kind), ['checkpoint','resume','exit']);
    assert.equal(r.checkpoint_boundary, null, 'no writable exit record exists during checkpoint suspension');
    const [checkpoint, resume, exit] = r.stops;
    assert(Number.isSafeInteger(checkpoint.pc)); assert.equal(resume.pc, checkpoint.pc);
    assert.equal(checkpoint.version, resume.version);
    assert.equal(checkpoint.bind_version, resume.bind_version);
    assert(number(exit.version) > number(resume.version));
    assert(number(exit.bind_version) > number(resume.bind_version));
    assert.equal(r.boundary_commits, 1);
  }],
  'review-13': ['components/objects components/env components/stream', r => {
    assert.deepEqual(r.runs.map(x => x.path), ['untaken','wait-before-store','write-through-alias']);
    for (const x of r.runs.slice(0, 2)) {
      assert.equal(number(x.after), number(x.before)); assert.equal(x.changes, 0); assert.equal(x.trial_private, false);
    }
    const written = r.runs[2];
    assert.equal(number(written.after), number(written.before) + 1n);
    assert.equal(written.changes, 1); assert.deepEqual(written.alias_reads, [42,42]);
  }],
  'review-15': ['components/model components/activity agents/organizer runtime/install', r => {
    oid(r.request); oid(r.activity); assert.equal(r.wait_kind, 'model');
    assert.equal(r.wait_target, r.request); assert.equal(r.completed_request, r.request);
    assert.equal(r.dispatches_while_pending, 0); assert.equal(r.resumptions, 1);
  }],
  'review-16': ['components/model components/context', r => {
    oid(r.context); assert.deepEqual(r.attempts, ['partial', 'complete']);
    assert.deepEqual(r.history, ['original', 'parallel writer', 'complete']);
    assert.equal(r.writer_commits, 1); assert.equal(r.output_commits, 1); assert.equal(r.billed_outputs, 1);
  }],
  'review-17': ['components/context components/event agents/organizer', r => {
    oid(r.context);
    assert.equal(new Set(r.subscribers).size, 2); r.subscribers.forEach(oid);
    const after = r.after ?? r.after_reopen;
    for (const wakes of [r.before, after]) {
      assert.deepEqual(wakes.map(w => w.agent).sort(), [...r.subscribers].sort());
      assert.equal(new Set(wakes.map(w => w.event)).size, 1);
      for (const w of wakes) { oid(w.event); assert.equal(w.source, r.context); assert(number(w.bytes) > 0n); }
    }
    assert.notEqual(r.before[0].event, after[0].event);
  }],
};

export function reviewCheck(name, evidence) { probes[name][1](evidence); }

async function guestProbe(name, guest) {
  const prefix = 'm4 ' + name + ' ';
  const record = await guest.expectLine(new RegExp('^' + prefix + '\\{'));
  reviewCheck(name, JSON.parse(record.slice(prefix.length)));
  await guest.expectLine(name + ': ok');
}

const entries = Object.entries(probes).map(([name, [paths]]) => ({
  name, paths: ['tests/review.mjs', 'tests/object-id.mjs', ...paths.split(' ')], optionalEntry: true, run: guest => guestProbe(name, guest),
}));

for (const entry of entries) {
  if (['review-04', 'review-05', 'review-06', 'review-13'].includes(entry.name)) {
    entry.guestProbes = true;
    entry.paths.push('tests/guest-probes/runtime-scenarios');
  }
}

const growth = entries.find(entry => entry.name === 'review-17');
growth.guestProbes = true;
growth.paths.push('tests/guest-probes/src/notifications.rs');
growth.runSequence = boot => boot('test-context-growth', growth.run);

for (const name of ['review-15', 'review-16']) {
  const entry = entries.find(e => e.name === name);
  const script = name === 'review-15' ? [{ text: 'organized', delay_ms: 300 }] : [
    { text: ['partial', 'unreachable'], delay_ms: 25, disconnect_after: 1 },
    { text: 'complete', usage: { prompt_tokens: 7, completion_tokens: 1 } },
  ];
  entry.runSequence = boot => withGuestModel(script, async requests => {
    await boot(name, entry.run);
    assert.equal(requests.length, script.length);
    if (name === 'review-16') {
      assert(!requests[1].messages.some(m => m.role === 'assistant' && m.content?.includes('partial')));
    }
  });
}

export function checkDependencies(packages, root) {
  const forbidden = new Set(packages.filter(p => ['runtime/agent/Cargo.toml', 'runtime/install/Cargo.toml',
    'agents/install/Cargo.toml'].includes(relative(root, p.manifest_path))).map(p => p.name));
  const agents = packages.filter(p => /^agents\/(?!install\/)[^/]+\/Cargo\.toml$/.test(relative(root, p.manifest_path)));
  assert(agents.length && forbidden.size, 'missing Agent packages or runtime in cargo metadata');
  const bad = agents.flatMap(p => p.dependencies.filter(d => !d.kind && forbidden.has(d.name)).map(d => p.name + ' -> ' + d.name));
  assert.deepEqual(bad, [], 'system Agent implementation depends on a concrete runtime or assembly');
  return { agents: agents.length, forbiddenEdges: bad.length };
}

entries.push({ name: 'review-14', paths: ['agents', 'runtime', 'tests/review.mjs'], async runHost({ cwd, signal, observe }) {
  const { stdout } = await execute('cargo', ['metadata','--offline','--no-deps','--format-version','1'], { cwd, signal, maxBuffer: 8 * 1024 * 1024 });
  const driven = await readFile(join(cwd, 'agents/install/src/driven.rs'), 'utf8').catch(error => {
    if (error.code === 'ENOENT') return '';
    throw error;
  });
  assert.doesNotMatch(driven, /\.(?:require|get)\s*::\s*<\s*Arc\s*<\s*(?:stream::)?StreamRuntime\s*</,
    'running model driver looks up a concrete stream runtime');
  const counts = checkDependencies(JSON.parse(stdout).packages, cwd);
  observe?.('cargo', 'matched', 'agents=' + counts.agents + ' forbidden_dependency_edges=' + counts.forbiddenEdges);
} });

entries.push({ name: 'review-19', paths: ['runtime/harness', 'components/env', 'agents/install', 'tests/review.mjs'],
  optionalEntry: true, async runSequence(boot) {
    await withGuestModel([{ text: 'catalog received' }], async requests => {
      await boot('review-19', guest => guest.expectLine('review-19: ok'));
      assert.equal(requests.length, 1);
      const tools = requests[0].tools.map(t => t.function);
      assert(tools.some(t => t.name === 'before'));
      assert(!tools.some(t => t.name === 'removed'));
      const after = tools.find(t => t.name === 'after');
      assert(after, 'tool after removed slot missing from provider request');
      assert.equal(after.description, 'documented by the environment');
      assert.equal(after.parameters.properties.value.description, 'number from the binding');
    });
  } });

export const reviewScenarios = entries;
