export async function run(guest) {
  await guest.expectLine('agent-os: x86_64 scenario=fragment');
  await guest.expectLine(/^fragment: recovered Divide offset=\d+$/);
  // The guest runs the original hand-written fragment again after recovery
  // and checks its exit number and frame before reporting completion.
  await guest.expectLine('fragment: ok');
}
