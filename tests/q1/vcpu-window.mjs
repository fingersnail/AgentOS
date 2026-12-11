// Host observations at the workload's start and end. All QEMU threads share the process CPU counters.
import { execFileSync } from 'node:child_process';
import { readFileSync, statSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';

const read = path => readFileSync(path, 'utf8');

export async function vcpuWindow(env, count, getThreads) {
  if (!env?.Q1_USAGE) return;
  const data = { expected_cpus: count, rss_samples: 0 };
  let tids = [], timer, page;
  let kvm = false;
  try {
    const found = await getThreads();
    if (found.length !== count || new Set(found).size !== count || !found.every(tid => Number.isSafeInteger(tid) && tid > 0)) {
      throw new Error('QMP did not identify the expected vCPUs');
    }
    tids = found;
    data.qemu_pid = Number(/^Tgid:\s+(\d+)$/m.exec(read(`/proc/${tids[0]}/status`))[1]);
    data.host_tick_hz = Number(execFileSync('getconf', ['CLK_TCK'], { encoding: 'utf8' }));
    page = Number(execFileSync('getconf', ['PAGESIZE'], { encoding: 'utf8' }));
    const argv = read(`/proc/${data.qemu_pid}/cmdline`).split('\0');
    kvm = argv.some((arg, i) => arg === '-machine' && argv[i + 1]?.split(',').includes('accel=kvm'));
    const memory = /^(\d+)([MG]?)$/i.exec(argv[argv.indexOf('-m') + 1]);
    if (memory) data.guest_memory_mib = Number(memory[1]) * (memory[2].toUpperCase() === 'G' ? 1024 : 1);
    const drive = argv.find(value => value.includes('id=d0,') && value.startsWith('file='));
    if (drive) {
      const path = /^file=((?:[^,]|,,)+),/.exec(drive)?.[1];
      if (path) data.guest_disk_mib = statSync(path.replaceAll(',,', ',')).size / 1048576;
    }
  } catch (error) {
    data.reason = error.message;
  }
  function qemu(boundary = false) {
    const before = boundary && kvm ? Number(process.hrtime.bigint()) : null;
    const line = read(`/proc/${data.qemu_pid}/stat`);
    const after = before === null ? null : Number(process.hrtime.bigint());
    const f = line.slice(line.lastIndexOf(')') + 2).trim().split(/\s+/);
    const rss = Number(f[21]) * page;
    data.peak_rss_bytes = Math.max(data.peak_rss_bytes ?? 0, rss);
    data.rss_samples++;
    const row = { start_ticks: Number(f[19]), user_ticks: Number(f[11]), system_ticks: Number(f[12]), rss_bytes: rss };
    if (before !== null && /^\d+$/.test(f[40])) {
      Object.assign(row, { pid: Number(line.slice(0, line.indexOf(' '))), kvm_guest_ticks: Number(f[40]),
        kvm_sample_before_ns: before, kvm_sample_after_ns: after });
    }
    return row;
  }
  return function sample(boundary) {
    try {
      if (boundary === 'end') clearInterval(timer);
      const processSample = data.qemu_pid && page && data.host_tick_hz ? qemu(true) : null;
      const at = Number(process.hrtime.bigint());
      const threads = {};
      const result = { at_ns: at, threads, qemu: processSample };
      for (const tid of tids) {
        try {
          const [run, wait] = read(`/proc/${tid}/schedstat`).trim().split(/\s+/).map(Number);
          threads[tid] = [run, wait];
        } catch (error) {
          // A vCPU can retire after the workload boundary while the QEMU
          // process sample above is still valid. Keep both observations.
          (result.thread_errors ??= {})[tid] = error.message;
        }
      }
      data[boundary] = result;
      if (boundary === 'start' && processSample) {
        timer = setInterval(() => { try { qemu(); } catch (e) { data.rss_error = e.message; } }, 10);
        timer.unref();
      }
    } catch (error) {
      data[boundary] = { reason: error.message };
    }
    if (boundary === 'start' && env.Q1_FIXED_DIVERGENCES) {
      writeFileSync(join(dirname(env.Q1_USAGE), 'vcpu-start.json'), JSON.stringify(data));
    }
    if (boundary === 'end') writeFileSync(join(dirname(env.Q1_USAGE), 'vcpu-window.json'), JSON.stringify(data));
  };
}
