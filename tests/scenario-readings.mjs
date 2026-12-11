import assert from 'node:assert/strict';
import { ScenarioSkipped } from './qemu.mjs';

const formats = {
  d52: /^(?:d52 value|reading) (\w+) (\d+)$/,
  d53: /^d53 value ([a-z][a-z0-9_]*) (\d+)$/,
};

// Collect driver observations and readings components publish directly to the UART across boots.
export function withReadings(scenario, series, missingFields, indexedKeys = []) {
  return { ...scenario, paths: [...(scenario.paths ?? []), 'tests/scenario-readings.mjs'],
    async runSequence(boot, options) {
      const counts = new Map();
      const positive = new Set();
      let lost = false;
      let invalid;
      function collect(line, observe) {
        const match = formats[series].exec(line);
        if (match) {
          const [, key, raw] = match;
          const value = Number(raw);
          if (!Number.isSafeInteger(value)) {
            if (series === 'd52') assert.fail('invalid reading ' + line);
            invalid ??= line;
            return;
          }
          if (series === 'd52' && key.startsWith('halt_ppm_')) assert(value <= 1_000_000, line);
          counts.set(key, (counts.get(key) ?? 0) + 1);
          if (value > 0) positive.add(key);
          // The report coalesces identical lines. Keep the invocation number for per-call samples.
          if (indexedKeys.includes(key)) observe(series + ' sample ' + key + ' ' + counts.get(key) + ' ' + raw);
        } else if (line.startsWith(series + ' value ')) {
          if (series === 'd52') assert.fail('malformed counter ' + line);
          invalid ??= line;
          return;
        }
        if (series === 'd53' && line.startsWith('d53 capture-lost ')) lost = true;
        observe(line);
      }
      await scenario.runSequence((phase, run, args) => {
        let observe;
        let tail = '';
        const fromGuest = guest => {
          observe = line => collect(line, guest.observe);
          return run({ ...guest, observe });
        };
        if (series === 'd52') return boot(phase, fromGuest, args);
        return boot(phase, fromGuest, { ...args, onUart(chunk) {
          args?.onUart?.(chunk);
          const lines = (tail + chunk.toString()).split('\n');
          tail = lines.pop();
          for (const row of lines) {
            const line = row.trimEnd();
            if (observe && /^d53 (?:value|span|capture-lost) /.test(line)) observe(line);
          }
        } });
      }, options);
      assert.equal(invalid, undefined, 'malformed D53 reading ' + invalid);
      const missing = missingFields(counts, positive);
      if (lost) missing.add('capture-lost');
      if (missing.size) throw new ScenarioSkipped('前提未满足，组件读数缺项 ' + [...missing].join(', '));
    }
  };
}
