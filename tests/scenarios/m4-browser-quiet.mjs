import { paths as browserPaths, runBrowser } from './m4-browser.mjs';

export { network, optionalEntry } from './m4-browser.mjs';
export const paths = [...browserPaths, 'tests/uart-counts.mjs', 'tests/scenarios/m4-browser.mjs'];

export async function runSequence(boot, options) {
  return runBrowser(boot, options, false);
}
