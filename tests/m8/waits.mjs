import { createHash } from 'node:crypto';
import { readFile } from 'node:fs/promises';

// A clean guest prints no lines. Verify the frozen build before treating silence as zero.
export async function checkWaitKernel(elf, receipt) {
  if (!elf) throw new Error('M8 wait audit needs --kernel from the release build');
  const [bytes, data] = await Promise.all([readFile(elf), readFile(receipt, 'utf8')]);
  const build = JSON.parse(data);
  const sha = createHash('sha256').update(bytes).digest('hex');
  if (build.sha256 !== sha || !build.wait_diagnostics || !bytes.includes('no-switch-wait: ')
      || build.features.includes('diagnostics') || build.profile.debug_assertions || build.profile.test)
    throw new Error('M8 wait audit requires the recorded release ELF with T0217 exit diagnostics');
}

export function checkWaitLine(line) {
  if (!line.startsWith('no-switch-wait: ') || line === 'no-switch-wait: returned') return;
  const match = /^no-switch-wait: (.+) count=([0-9]+)$/.exec(line);
  if (!match || BigInt(match[2]) !== 0n) throw new Error('M8 NoSwitch ' + line);
}
