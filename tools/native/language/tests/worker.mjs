import {createServer} from 'node:net';
import {once} from 'node:events';
import assert from 'node:assert/strict';
import {cases, verifyWorkers} from './worker-cases.mjs';
import {resolve} from 'node:path';
import {fixedBatch} from '../../../../tests/fixed-chat.mjs';
import {runScenario} from '../../../../tests/qemu.mjs';

assert.equal(process.env.AGENT_OS_VM_RESERVED, '1');
assert(!process.env.AGENT_OS_TOOL_VOLUME);
// Pick an unprivileged loopback port under the VM lease so the runner
// uses direct forwarding and keeps every temporary path in private output.
const portProbe = createServer();
portProbe.listen(0, '127.0.0.1');
await once(portProbe, 'listening');
const hostPort = portProbe.address().port;
portProbe.close();
await once(portProbe, 'close');
await runScenario('native-tools', {
  network:true, accel:'kvm', memoryMiB:1024, diskMiB:128, smp:2,
  runSequence:boot => fixedBatch(boot, cases, {
    files:{},
    afterGateway:verifyWorkers,
  })
}, {hostPort, cwd:process.cwd(), runner:resolve('tools/run-qemu.sh'), kernel:resolve(process.argv[2]),
    timeoutMs:120000, onEvidence:() => {}});
console.log('28 native worker commands passed');
