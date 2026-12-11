import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { withReadings } from '../scenario-readings.mjs';
import { linuxScenario } from './linux.mjs';
import { nativeScenario, reused } from './workloads.mjs';
import { busyCli, gatewayDelivery } from './gateway.mjs';
import { gatewayDeliveryPeer } from './delivery-peer.mjs';
import { archived } from './offline.mjs';

const cases = JSON.parse(readFileSync(new URL('./cases.json', import.meta.url)));

export function measured(scenario, spec) {
  return withReadings(scenario, 'd53', (counts, positive) => {
    const missing = new Set(Object.keys(spec.metrics).filter(key =>
      (counts.get(key) ?? 0) < (spec.samples?.[key] ?? 1)));
    for (const [key, expected] of Object.entries(spec.exactSamples ?? {})) {
      if (counts.get(key) !== expected) missing.add(key);
    }
    for (const key of spec.positive ?? []) {
      if (counts.has(key) && !positive.has(key)) missing.add(key + '>0');
    }
    if (spec.dropEvery && counts.has('net_dropped')) {
      assert(positive.has('net_dropped'), 'netstack.drop_every=' + spec.dropEvery + ' produced zero drops');
      if (counts.has('retransmissions')) assert(positive.has('retransmissions'), 'no retransmissions after a measured drop');
    }
    return missing;
  }, Object.keys(spec.exactSamples ?? {}));
}

export const d53Scenarios = Object.entries(cases).map(([name, spec]) => {
  if (spec.offline) return archived(name, spec.offline);
  const delivery = spec.delivery === 'peer' ? gatewayDeliveryPeer : gatewayDelivery;
  const scenario = name === 'busy-cli' ? busyCli : spec.delivery ? delivery : spec.source ? reused(spec.source) : name.startsWith('linux-')
    ? linuxScenario(name.slice('linux-'.length)) : nativeScenario(name, spec);
  const owners = Object.values(spec.metrics).map(location => location.split('/src/')[0]);
  return measured({ ...scenario, name: 'd53-' + name, explicitOnly: true, optionalEntry: true,
    paths: [...new Set([...(scenario.paths ?? []), 'tests/d53', 'tests/fixtures/linux/d53_compat.c', 'tests/guest-probes', ...owners.map(path => path.split('::')[0])])] }, spec);
});
