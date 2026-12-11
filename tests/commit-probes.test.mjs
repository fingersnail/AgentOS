import assert from 'node:assert/strict';
import test from 'node:test';
import { regionOracle, checkNotifications } from './commit-probes.mjs';

function record(step, version = step + 1, initial = step === 0) {
  const words = Array.from({ length: 16 }, (_, j) => j + step * (step + 1) / 2);
  const frame = initial ? '-' : words.reduce((a, b) => a + b);
  const ids = ['environment', 'flow', 'region'].map(k => k + '_' + '0'.repeat(32));
  return ['region', 0, step, ...ids, version, frame, JSON.stringify([...words, step])].join(' ');
}

test('publication gaps, duplicate steps and missing sessions fail independently', () => {
  const start = () => { const p = regionOracle(1); p.record(record(0)); return p; };
  assert.throws(() => start().record(record(1, 3)), /gap/);
  assert.throws(() => start().record(record(1, 1)), /duplicate/);
  assert.throws(() => start().record(record(0)), /duplicate/);
  assert.throws(() => start().finish(), /missing session/);
});

function notifications() {
  const lines = [];
  for (let w = 0; w < 4; w++) {
    for (let t = 1; t <= 3; t++) {
      lines.push('commit ' + [w, t, t + 1].join(' '));
      for (let r = 0; r < 4; r++) {
        if (r === w) continue;
        if (t === 1) lines.push('subscription ' + r + ' ' + w);
        const id = (w * 3 + t).toString(16).padStart(32, '0');
        lines.push('notice ' + [r, w, t + 1, 4, w, 3, id].join(' '));
      }
    }
  }
  return lines;
}

test('a duplicate cannot stand in for a missing peer delivery, nor can another revision', () => {
  const lines = notifications();
  checkNotifications([...lines].reverse());
  const index = lines.findIndex(x => x.startsWith('notice'));
  assert.throws(() => checkNotifications(lines.filter((_, i) => i !== index)), /missing notifications/);
  assert.throws(() => checkNotifications([...lines, lines[index]]), /duplicate notification/);
  lines[index] = lines[index].replace('notice 1 0 2 ', 'notice 1 0 9 ');
  assert.throws(() => checkNotifications(lines), /revision/);
});
