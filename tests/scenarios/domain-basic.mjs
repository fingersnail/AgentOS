import assert from 'node:assert/strict';

export const optionalEntry = true;
export const paths = ['base/src/domain', 'iface/domain', 'docs/protocols/domain.md'];

export async function run(guest) {
  await guest.expectLine('domain-basic: ring=3 text=hello from ring 3 return=17');
  await guest.expectLine('domain-basic: fault=write present=false resumed=true fpu=ok int80=unsupported');
  await guest.expectLine('domain-basic: supervisor=denied rx_write=denied rw_execute=denied exception=6');
  await guest.expectLine('domain-basic: same_va first=90 second=57');
  await guest.expectLine('domain-basic: preempted=true other_activity=ran resumed=true');
  const timing = /^domain-basic: enter_exit_ns=(\d+) syscall_roundtrip_ns=(\d+) page_fault_ns=(\d+)$/;
  const values = timing.exec(await guest.expectLine(timing)).slice(1);
  assert(values.every(n => BigInt(n) > 0n), 'expected positive elapsed times, observed ' + values.join(', '));
  await guest.expectLine('domain-basic: ok');
}
