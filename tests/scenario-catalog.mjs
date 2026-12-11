import { readdir } from 'node:fs/promises';
import { relative, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { reviewScenarios } from './review.mjs';
import { smpScenarios } from './smp-scenarios.mjs';
import { linuxProbeScenarios } from './linux-probe-scenarios.mjs';
import { toolScenarios } from './tool-roundtrips.mjs';
import { d52Scenarios } from './d52/scenarios.mjs';
import { d53Scenarios } from './d53/scenarios.mjs';

export const root = fileURLToPath(new URL('../', import.meta.url));
const directory = new URL('./scenarios/', import.meta.url);

// A path can affect several components. Parent directories match their children
// in either direction, so a changed file and its component select the same tests.
const groups = [
  ['*', 'base kernel components/drivers components/netstack tools/run-qemu.sh iface/platform iface/serial iface/block iface/tcp scripts/env.sh .cargo Cargo.toml Cargo.lock tests/qemu.mjs tests/run-scenarios.mjs tests/scenario-catalog.mjs'],
  ['q2-trace-wakes', 'components/activity components/event runtime/agent runtime/install iface/activity iface/event docs/protocols/activity.md docs/protocols/event.md tests/q1_trace.py tests/q1/trace.py tests/q1/trace-guest.mjs'],
  ['boot fragment smp arp', 'tests/fixtures/qemu.mjs'],
  ['stream-tools web-echo web-model m4-demo m4-browser', 'tests/object-id.mjs'],
  ['fragment stream-runtime stream-example stream-checkpoint stream-trial stream-tools web-model', 'components/stream components/env iface/stream iface/environment docs/isa.md docs/isa-model.md'],
  ['echo measure-echo agent-wake-1000 dispatch-smp context-organize semantic-subscribe sched-policy', 'runtime/agent runtime/install components/activity components/context components/event components/objects components/objstore iface/activity iface/context iface/event iface/object'],
  ['echo measure-echo', 'agents/echo'],
  ['dispatch-smp sched-policy', 'agents/scheduler'],
  ['context-organize', 'agents/organizer'],
  ['semantic-subscribe', 'agents/matcher'],
  ['measure-echo stream-example agent-wake-1000 tls-client tls-proxy sched-policy stream-tools', 'components/measure iface/measure tools/decode-measure.py'],
  ['stream-example stream-checkpoint stream-trial agent-wake-1000 dispatch-smp web-echo', 'tests/m2-trace.mjs'],
  ['tcp-client net-model-http model-io harness-model web-model model-https model-real context-organize semantic-subscribe tls-proxy', 'components/model components/net iface/model iface/http tests/mock-model.mjs tests/guest-model.mjs'],
  ['model-io model-https', 'tests/guest-probes/model-interop/fixtures/retry-stream.json'],
  ['tcp-server net-http-ws web-echo web-model', 'components/net iface/net iface/http'],
  ['web-echo web-model', 'components/webgw iface/display'],
  ['web-echo web-model harness-model model-io model-https model-real', 'agents/install'],
  ['harness-model web-model', 'runtime/harness iface/harness iface/kernel tests/model-scripts'],
  ['tls-client tls-proxy model-https model-real', 'components/tls iface/tls tools/tls_fixture.py docs/protocols/boot-config.md'],
  ['linux-file-locks linux-file-sharing linux-file-windows linux-shell linux-pipe linux-gnu-grep linux-gnu-sort linux-gnu-sed linux-pthreads linux-exit-group linux-mapped linux-vfs-sync linux-pty linux-pty-namespace linux-socket-rights linux-null-device linux-null-bindings', 'components/linux iface/domain components/env docs/protocols/linux.md'],
  ['linux-shell linux-pipe linux-gnu-grep linux-gnu-sort linux-gnu-sed linux-pthreads linux-exit-group linux-pty linux-socket-rights linux-null-device', 'tests/compat-linux.mjs tests/fixtures/linux/compat-case.py tests/host/linux/compat.py docs/protocols/boot-config.md'],
  ['linux-pthreads linux-exit-group linux-mapped domain-threads domain-shared-exec', 'base/src/domain iface/domain docs/protocols/domain.md'],
  ['linux-mapped linux-vfs-sync context-shared-prefix', 'components/objects components/objstore iface/object docs/protocols/object.md'],
  ['context-shared-prefix activity-wait-target', 'runtime/install'],
  ['activity-wait-target linux-mapped linux-pthreads linux-exit-group', 'components/activity iface/activity docs/protocols/activity.md'],
  ['activity-wait-target context-paged', 'components/objects iface/object'],
  ['context-paged context-shared-prefix', 'components/context iface/context docs/protocols/context.md'],
  ['model-burst-1024 model-provider-pause model-rate-windows model-idle-pool', 'components/model components/net iface/model iface/http docs/protocols/model.md docs/protocols/boot-config.md'],
  ['model-burst-1024 model-provider-pause', 'agents/install components/context runtime/agent tests/model-load.mjs tests/mock-model.mjs tests/guest-model.mjs tools/tls-proxy.py tools/tls_relay.py'],
  ['model-burst-1024 model-provider-pause tcp-echo-1024 tls-echo-1024', 'components/netstack iface/tcp tests/guest-tls.mjs tools/tls_fixture.py'],
  ['model-burst-1024 model-provider-pause tls-echo-1024', 'components/tls iface/tls docs/protocols/tls.md'],
  ['tcp-echo-1024 tls-echo-1024', 'tests/connection-echo.mjs tests/fixtures/connection-echo.py tools/profile-connections.py docs/protocols/tcp.md docs/protocols/boot-config.md'],
  ['activity-wait-target context-paged model-rate-windows model-idle-pool', 'tests/component-tests.mjs'],
];

export async function loadScenarios() {
  const names = (await readdir(directory)).filter(n => n.endsWith('.mjs')).map(n => n.slice(0, -4)).sort();
  const files = await Promise.all(names.map(async name => {
    const scenario = await import(new URL(name + '.mjs', directory));
    const paths = new Set([`tests/scenarios/${name}.mjs`, ...(scenario.paths ?? [])]);
    for (const [members, tags] of groups) {
      if (members === '*' || members.split(' ').includes(name)) {
        for (const path of tags.split(' ')) paths.add(path);
      }
    }
    if (scenario.network || scenario.legacyGuestForward) paths.add('tests/fixtures/scenario-net');
    return { ...scenario, name, paths: [...paths] };
  }));
  const registered = [...reviewScenarios, ...smpScenarios, ...linuxProbeScenarios, ...toolScenarios, ...d52Scenarios, ...d53Scenarios];
  return [...files, ...registered.map(s => ({ ...s, paths: [...s.paths, ...groups[0][1].split(' ')] }))]
    .sort((a, b) => a.name.localeCompare(b.name, 'en'));
}

export function selectScenarios(catalog, names, touching) {
  for (const name of names) {
    if (!catalog.some(s => s.name === name)) throw new Error('unknown scenario: ' + name);
  }
  const paths = touching.map(p => relative(root, resolve(root, p)));
  const named = names.length ? [...new Set(names)].map(name => catalog.find(s => s.name === name)) : catalog;
  return named.filter(s => !paths.length || paths.some(p => !p || s.paths.some(tag =>
    p === tag || tag.startsWith(p + '/') || p.startsWith(tag + '/'))));
}

export async function runSelected(selected, jobs, execute, signal) {
  const queue = [...selected];
  async function worker() {
    while (queue.length && !signal.aborted) await execute(queue.shift());
  }
  await Promise.all(Array.from({ length: Math.min(jobs, queue.length) }, worker));
}

export function forwardPorts(selected, first) {
  const ports = new Map();
  if (first === undefined) return ports;
  let port = first;
  for (const s of selected.filter(s => s.network)) {
    if (port > 65535) throw new Error('not enough host ports starting at ' + first);
    ports.set(s.name, port++);
  }
  return ports;
}
