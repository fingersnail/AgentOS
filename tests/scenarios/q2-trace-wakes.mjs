import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { mkdir } from 'node:fs/promises';
import { join, resolve } from 'node:path';
import { createInterface } from 'node:readline';
import { fileURLToPath } from 'node:url';
import { traceScenario } from '../q1/trace-guest.mjs';
import { ScenarioSkipped } from '../qemu.mjs';

export const { programFiles, network, smp, diskMiB } = traceScenario();
export const timeoutSeconds = 600;
export async function runSequence(boot, context) {
  const input = process.env.Q1_WAKE_TRACE;
  if (!input) throw new ScenarioSkipped('set Q1_WAKE_TRACE to the two-group D31 fixture');
  const output = resolve(process.env.Q1_WAKE_RESULTS || context.directory);
  await mkdir(output,{recursive:true});
  const server = spawn('python3',[fileURLToPath(new URL('../q1_trace.py',import.meta.url)),
    'serve','--trace',resolve(input),'--guest-summary',join(output,'guest-summary.json'),'--out',join(output,'model')],{stdio:['pipe','pipe','inherit']});
  const closed = once(server,'close');
  const lines = createInterface({input:server.stdout});
  try {
    const config = await Promise.race([once(lines,'line').then(([line]) => line),
      closed.then(() => { throw new Error('trace provider exited before readiness'); })]);
    const result = await traceScenario(input,output,config).runSequence(boot,context);
    server.stdin.end();
    const [status] = await closed;
    if (status !== 0) throw new Error('observed model calls differ from the input trace');
    return result;
  } finally {
    server.stdin.end();
    lines.close();
    await closed;
  }
}
