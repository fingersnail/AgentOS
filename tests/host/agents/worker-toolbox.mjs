import { stat, writeFile } from 'node:fs/promises';
import { join } from 'node:path';

// Every applet maps the same immutable BusyBox executable in the Linux package.
export async function workerToolbox(directory) {
  const binary = '/bin/busybox';
  const {size} = await stat(binary);
  const applets = ['busybox', 'sh', 'cat', 'sort', 'uniq', 'wc', 'awk', 'sed', 'tr', 'head', 'tail', 'printf', 'stat'];
  const windows = Object.fromEntries(applets.map(name => ['/bin/' + name, [0, size]]));
  const manifest = join(directory, 'linux-tools.json');
  await writeFile(manifest, JSON.stringify(windows));
  return {'linux-tools.json': manifest, 'linux-tools.pack': binary};
}
