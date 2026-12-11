import { paths, probeSequence } from './compat-probes.mjs';
import { kernelFeatures } from './linux.mjs';

function linuxCases(source, modes, workers, extraSources = [], prefix = 'linux-vm-') {
  return modes.map(mode => ({
    name: prefix + mode, paths, kernelFeatures, smp: Math.max(workers, 2), programFiles: true, timeoutSeconds: 35,
    runSequence: probeSequence(source, [mode], workers, extraSources),
  }));
}

export const linuxProbeScenarios = [
  ...linuxCases('vm_semantics.c', ['zero', 'sparse', 'private', 'exec', 'unmap', 'protect', 'shared'], 1, ['vm_stack.S']),
  ...linuxCases('smp_vm.c', ['smp-unmap', 'smp-protect', 'smp-remap', 'smp-region'], 2),
  ...linuxCases('sched_calls.c', ['busy-dispatch', 'syscalls'], 2, [], 'linux-'),
];
