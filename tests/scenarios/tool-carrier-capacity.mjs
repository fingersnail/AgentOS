export const paths = ['base/src/carriers.rs', 'agents/install/src/tool_carriers.rs',
  'agents/install/src/tool_carriers/capacity_test.rs'];
export const smp = 1;

export async function run(guest) {
  const counts = await guest.expectLine(/^tool-carrier-capacity: held=\d+ before=\d+ after=\d+$/);
  guest.observe(counts);
  await guest.expectLine('tool-carrier-capacity: ok');
}
