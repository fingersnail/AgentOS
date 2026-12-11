import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { withReadings } from '../scenario-readings.mjs';

const required = JSON.parse(readFileSync(new URL('./metrics.json', import.meta.url), 'utf8'));

export function measuredScenario(scenario) {
  const name = scenario.name.slice('d52-'.length);
  const fields = required[name];
  assert(Array.isArray(fields), scenario.name);
  return withReadings(scenario, 'd52', (counts, positive) => {
    const missing = new Set();
    for (const key of fields) if (!counts.has(key)) missing.add(key);
    if (name === 'fault-race' && !positive.has('spurious_resumed')) missing.add('spurious_resumed (未观察到已映射页的缺页返回)');
    if (name.startsWith('wake-')) {
      for (const load of ['idle','busy']) {
        if (counts.get('ready_' + load + '_ns') !== counts.get('host_' + load + '_ns'))
          missing.add('host_' + load + '_ns');
      }
    }
    if (name === 'file-tools') {
      const perTool = { file_read_processes: 5, file_write_processes: 2, file_edit_processes: 3 };
      for (const key of fields) {
        const expected = perTool[key] ?? 10;
        if (counts.has(key) && counts.get(key) !== expected)
          missing.add(key + ' (期望 ' + expected + ' 个调用样本)');
      }
    }
    return missing;
  });
}
