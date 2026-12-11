import assert from 'node:assert/strict';
import test from 'node:test';
import { checkTimers } from './scenarios/tool-timers.mjs';
import { checkReplies } from './scenarios/delegation-reply-versions.mjs';
function timerRecording() {
  const lines = [];
  for (const [i, pair] of [[9, 23], [12, 20], [16, 11], [20, 14]].entries()) {
    const id = (i + 10).toString(16);
    let t = i * 100;
    const waits = [];
    lines.push('q1 trace ' + JSON.stringify({kind: 'wake', turn_id: 'T' + i, instance: 'g0', agent_id: 'A' + i}));
    const schedule = () => lines.push(['agent.turn', 'schedule', id, '0', t, t + 5, 0, 0].join(' '));
    schedule();
    for (const ms of pair) {
      t += 10;
      const due = t + ms * 1e6;
      waits.push(['tool', t, due]);
      lines.push(['agent.turn', 'timer', id, '0', t, t, due, 0].join(' '));
      t = due + i;
      schedule();
    }
    lines.push('agent.finished ' + JSON.stringify({turn_id: 'T' + i, instance: 'g0', waits, finished: t + 8}));
  }
  return lines;
}

test('timer distribution needs one claim per deadline, including when total counts still match', () => {
  const rows = timerRecording();
  const result = checkTimers(rows);
  assert.deepEqual(result.values, [5, 5, 6, 6, 7, 7, 8, 8]);
  assert.equal(result.median, 6.5);
  const claims = rows.flatMap((v, i) => v.startsWith('agent.turn schedule a ') ? [i] : []);
  const duplicated = [...rows];
  duplicated[claims[2]] = rows[claims[1]];
  assert.throws(() => checkTimers(duplicated), /one deadline-to-resume claim/);
  assert.throws(() => checkTimers(rows.filter((_, i) => i !== claims[2])), /one claim per timer/);
  assert.throws(() => checkTimers([...rows, rows[0]]), /duplicate wake/);
});

test('a repeated projection, an unchanged revision and a reused click output are independently visible', () => {
  const texts = ['同一委托的第一次统计', '同一委托的修订统计', '单独回答用户点击'];
  const reply = (i, id, version) => ({message: 'm', text: texts[i], output: {id: 'output_' + id.repeat(32), version}});
  const a = reply(0, 'a', '7'), b = reply(1, 'a', '12'), c = reply(2, 'b', '1');
  checkReplies([a, b, c], 'm');
  assert.throws(() => checkReplies([a, a, b, c], 'm'), /one projection/);
  assert.throws(() => checkReplies([a, reply(1, 'b', '12'), c], 'm'), /original output/);
  assert.throws(() => checkReplies([a, reply(1, 'a', '7'), c], 'm'), /advance the version/);
  assert.throws(() => checkReplies([a, b, reply(2, 'a', '13')], 'm'), /separate output/);
});
