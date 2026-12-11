import assert from 'node:assert/strict';
import { identifier, one, ordered, readTrace, same } from '../m2-trace.mjs';

export async function run(guest, cpus = 1) {
  const trace = await readTrace(guest, 'stream-example');
  const miss = one(trace, 'code-miss');
  const fill = one(trace, 'code-fill');
  const resume = one(trace, 'code-resume');
  for (const field of ['flow', 'activity', 'exit', 'frame']) identifier(miss[field], field);
  same(miss, fill, 'flow', 'exit');
  same(miss, resume, 'flow', 'activity', 'exit', 'frame');
  identifier(fill.fragment, 'statistics fragment');
  identifier(miss.event, 'code-missing event');
  assert.equal(fill.cause, miss.event);
  same(fill, resume, 'fragment');
  assert(BigInt(miss.time_ns) <= BigInt(resume.time_ns), 'negative code wait');

  const call = one(trace, 'binding-miss');
  const bind = one(trace, 'binding-fill');
  const retry = one(trace, 'binding-retry');
  same(resume, call, 'flow', 'activity');
  assert.equal(call.name, 'summarize');
  identifier(call.env, 'environment');
  identifier(call.pc, 'suspended instruction');
  assert(Array.isArray(call.args));
  identifier(call.event, 'binding-missing event');
  assert.equal(bind.cause, call.event);
  same(call, bind, 'env', 'name');
  assert.notEqual(identifier(bind.implementation_flow, 'implementation flow'), call.flow);
  same(bind, retry, 'implementation_flow');
  same(call, retry, 'flow', 'activity', 'env', 'name', 'pc', 'args');
  assert(BigInt(call.time_ns) <= BigInt(retry.time_ns), 'negative binding wait');

  const edit = one(trace, 'replace');
  const current = one(trace, 'current-iteration');
  const next = one(trace, 'next-iteration');
  same(miss, edit, 'flow');
  same(edit, current, 'flow');
  same(edit, next, 'flow');
  assert.notEqual(identifier(edit.agent, 'optimizer'), identifier(fill.agent, 'main agent'));
  assert.notEqual(identifier(edit.old_version, 'old version'), identifier(edit.new_version, 'new version'));
  assert.equal(current.version, edit.old_version);
  assert.equal(next.version, edit.new_version);
  ordered(trace, edit, current, next);

  const result = one(trace, 'result-written');
  const report = one(trace, 'report-read');
  same(result, resume, 'flow');
  identifier(result.region, 'result region');
  same(result, report, 'region');
  assert.notEqual(identifier(report.agent, 'report agent'), fill.agent);
  // Fixed input A=[2,4], B=[6]. Counts also expose a repeated accumulation after retry.
  assert.deepEqual(report.counts, { A: 2, B: 1 });
  assert.deepEqual(report.means, { A: 3, B: 6 });
  ordered(trace, miss, fill, resume, call, bind, retry, result, report);
  ordered(trace, next, report);

  // Match the independent measurement export by subject. Export order may
  // differ from serial event order when the guest drains its per-CPU buffer.
  const measured = new Map();
  for (const [stage, subject] of [
    [miss, 'flow'], [fill, 'flow'], [resume, 'flow'], [call, 'env'], [bind, 'env'], [retry, 'env'],
    [edit, 'flow'], [current, 'flow'], [next, 'flow'], [result, 'region'], [report, 'region'],
  ]) {
    const points = trace.filter(r => r.kind === 'measure' && r.point === stage.kind && r.object === stage[subject]);
    assert.equal(points.length, 1, `expected one measurement for ${stage.kind} on ${stage[subject]}`);
    const [point] = points;
    if (stage.activity !== undefined) same(stage, point, 'activity');
    if (stage.event !== undefined) assert.equal(point.cause, stage.event);
    if (stage.cause !== undefined) same(stage, point, 'cause');
    assert(Number.isInteger(point.cpu) && point.cpu >= 0 && point.cpu < cpus, 'measurement CPU outside requested range');
    measured.set(stage, BigInt(point.time_ns));
  }
  for (const chain of [[miss, fill, resume, call, bind, retry, result, report], [edit, current, next, report]]) {
    for (let i = 1; i < chain.length; i++) {
      assert(measured.get(chain[i - 1]) <= measured.get(chain[i]), `measurement order at ${chain[i].kind}`);
    }
  }
  const cpu = kind => trace.find(r => r.kind === 'measure' && r.point === kind).cpu;
  return { binder: cpu('binding-fill'), resumed: cpu('binding-retry') };
}
