export async function run(guest) {
  await guest.expectLine('boot: ok');
}
