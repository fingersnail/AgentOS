import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { writeFile } from 'node:fs/promises';
import { join } from 'node:path';

export function seriesSequence(name, ...labels) {
  const series = new RegExp('^(' + labels.join('|') + ') ');
  return async (boot, {directory}) => {
    const count = Number(process.env.AGENT_OS_INCREMENTAL_ROWS || 1000);
    assert(Number.isInteger(count) && count >= 3 && count <= 1000, 'AGENT_OS_INCREMENTAL_ROWS must be 3..1000');
    const file = join(directory, 'rows');
    await writeFile(file, String(count));
    await boot(name, async guest => {
      const line = await guest.expectLine(series, {reportMatch: false});
      const [, label] = series.exec(line);
      const values = JSON.parse(line.slice(label.length + 1));
      assert.equal(values.length, count);
      assert(values.every(n => Number.isSafeInteger(n) && n >= 0));
      guest.observe(label + ' by row starting at 1 ' + JSON.stringify(values));
      await guest.expectLine(name + ': ok');
    }, {files: {'row-count': file}});
  };
}

export const sha = bytes => createHash('sha256').update(bytes).digest('hex');
export function historyBodies(firstSeal, count) {
  assert.match(firstSeal, /^[0-9a-f]{64}$/);
  const key = sha(Buffer.concat([Buffer.from('mock'), Buffer.from(firstSeal, 'hex')]));
  return Array.from({length: count}, (_, turn) => {
    const messages = [];
    for (let i = 0; i <= turn; i++) {
      messages.push({role: 'user', content: 'turn ' + i});
      if (i < turn) messages.push({role: 'assistant', content: 'answer ' + i});
    }
    return Buffer.from(JSON.stringify({model: 'mock', messages, stream: true,
      stream_options: {include_usage: true}, prompt_cache_key: key}));
  });
}
