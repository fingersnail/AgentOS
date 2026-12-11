import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { writeFile } from 'node:fs/promises';
import { join } from 'node:path';

export const guestProbes = true;
export const programFiles = true;
export const scratchDisk = false; // The guest writes its timer and claim probes to serial.
export const kernelFeatures = 'turn-profile';
export const smp = 4;
export const paths = ['agents/install/src/trace', 'runtime/agent', 'runtime/install', 'components/activity', 'iface/activity'];
const durations = [[9, 23], [12, 20], [16, 11], [20, 14]];

function trace() {
  const group = {agents: [], components: [], wires: [], events: [], steps: [], route_plan: {}, messages: [], turns: []};
  for (const [i, waits] of durations.entries()) {
    const id = 'A' + i;
    group.agents.push({agent_id: id});
    group.messages.push({message_id: 'M' + i, receiver_agent_id: id, at_ms: 0});
    group.turns.push({turn_id: 'T' + i, trigger_message_id: 'M' + i, agent_id: id, at_ms: 0,
      phases: waits.map((duration_ms, j) => ({segment_id: id + '-' + j, kind: 'tool', duration_ms}))});
  }
  return {schema: 1, groups: {G: group}, copies: [{instance: 'g0', template: 'G', offset_ms: 0}],
    route_plan_sha256: createHash('sha256').update('{"G":{}}').digest('hex')};
}

export function checkTimers(lines) {
  const traceRows = lines.filter(l => l.startsWith('q1 trace {')).map(l => JSON.parse(l.slice(9)));
  const finished = lines.filter(l => l.startsWith('agent.finished ')).map(l => JSON.parse(l.slice(15)));
  const spans = lines.filter(l => l.startsWith('agent.turn ')).map(l => {
    const [, phase, id, , begin, end, value] = l.split(' ');
    return {phase, id, begin: Number(begin), end: Number(end), value: Number(value)};
  });
  const timer = spans.filter(r => r.phase === 'timer');
  assert.equal(timer.length, durations.flat().length, 'timer registrations (ELF needs turn-profile)');
  assert.equal(finished.length, durations.length, 'number of completed turns');
  const agents = new Set();
  const delays = [];
  for (const [i, waits] of durations.entries()) {
    const matches = r => r.instance === 'g0' && r.turn_id === 'T' + i;
    const wakes = traceRows.filter(r => r.kind === 'wake' && matches(r));
    assert.deepEqual(wakes.map(r => r.agent_id), ['A' + i], 'wrong or duplicate wake for turn T' + i);
    const done = finished.filter(matches);
    assert.equal(done.length, 1, 'completion count for turn T' + i);
    const detail = done[0];
    assert.deepEqual(detail.waits.map(([kind, begin, due]) => [kind, due - begin]),
      waits.map(ms => ['tool', ms * 1e6]), 'tool durations for turn T' + i);
    const deadlines = detail.waits.map(w => w[2]);
    const ids = [...new Set(timer.filter(r => r.value === deadlines[0]).map(r => r.id))]
      .filter(id => deadlines.every(d => timer.some(r => r.id === id && r.value === d)));
    assert.equal(ids.length, 1, 'expected a unique activity with both deadlines for T' + i);
    const [id] = ids;
    assert(!agents.has(id), 'two independent Agents used the same timer activity');
    agents.add(id);
    const claims = spans.filter(r => r.id === id && r.phase === 'schedule');
    assert.equal(claims.length, waits.length + 1, 'expected initial dispatch and one claim per timer in T' + i);
    for (const [j, due] of deadlines.entries()) {
      const limit = detail.waits[j + 1]?.[1] ?? detail.finished;
      const claimed = claims.filter(r => r.end >= due && r.end <= limit);
      assert.equal(claimed.length, 1, 'expected one deadline-to-resume claim for T' + i + ' wait ' + j);
      delays.push(claimed[0].end - due);
    }
  }
  delays.sort((a, b) => a - b);
  const middle = Math.floor(delays.length / 2);
  return {unit: 'ns', samples: delays.length, min: delays[0], median: (delays[middle - 1] + delays[middle]) / 2,
    p95: delays[Math.ceil(delays.length * .95) - 1], max: delays.at(-1), values: delays};
}

export async function runSequence(boot, {directory}) {
  const input = join(directory, 'q1-trace.json'), config = join(directory, 'switches');
  await writeFile(input, JSON.stringify(trace()));
  await writeFile(config, 'TRACE_TURN_DETAIL=1\nTURN_PROFILE_COSTS=1\n');
  await boot('bench-q1-trace', async guest => {
    const lines = await guest.serialMatching(/^agent\.(?:turn (?:timer|schedule) |finished )|^q1 trace \{.*"kind":"wake"|^bench-q1-trace: ok$/);
    assert.equal(lines.at(-1), 'bench-q1-trace: ok');
    const dist = JSON.stringify(checkTimers(lines));
    console.log('工具定时器到期至领取 ' + dist);
    guest.observe('deadline_to_claim ' + dist);
  }, {config, files: {'q1-trace.json': input}});
}
