import assert from 'node:assert/strict';
import { bytes, identifier, one, ordered, readTrace, same } from '../m2-trace.mjs';

export async function run(guest) {
  const trace = await readTrace(guest, 'stream-trial');
  const fork = one(trace, 'fork');
  const tried = one(trace, 'trial-ran');
  const commit = one(trace, 'commit');
  const next = one(trace, 'main-boundary');
  assert.notEqual(identifier(fork.main, 'main flow'), identifier(fork.trial, 'trial flow'));
  assert.equal(identifier(fork.frame, 'main boundary frame'), fork.trial_frame);
  assert.deepEqual(bytes(fork.main_bytes), bytes(fork.trial_bytes));
  same(fork, tried, 'main', 'trial', 'main_bytes', 'main_version', 'frame');
  assert.notDeepEqual(bytes(tried.trial_bytes), fork.main_bytes);
  assert.notEqual(identifier(tried.trial_version, 'trial version'), identifier(fork.main_version, 'main version'));
  same(tried, commit, 'main', 'trial', 'trial_version');
  same(fork, next, 'main', 'main_bytes');
  assert.equal(next.version, tried.trial_version);
  ordered(trace, fork, tried, commit, next);
}
