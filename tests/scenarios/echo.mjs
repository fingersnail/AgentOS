export const guestProbes = true;
export async function run(guest) {
  await guest.expectLine('agent-os: x86_64 scenario=echo');
  await guest.expectLine('echo from A');
  await guest.expectLine('smoke: ok');
}
