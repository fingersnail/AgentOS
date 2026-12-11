import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { promisify } from 'node:util';

// libtest exits successfully even if a renamed filter selects zero tests.
export function componentCases(pkg, target, ...names) {
  return async ({ cwd, signal, observe }) => {
    const args = ['test', '--quiet', '-j', '6', '-p', pkg, ...target, '--', '--exact', ...names, '--format', 'pretty'];
    const { stdout } = await promisify(execFile)('cargo', args, { cwd, signal, maxBuffer: 1024 * 1024 });
    const lines = stdout.split(/\r?\n/);
    for (const name of names) {
      const expected = 'test ' + name + ' ... ok';
      assert(lines.includes(expected), 'missing passed test ' + name + '\n' + stdout);
      observe?.(pkg, 'matched', expected);
    }
  };
}
