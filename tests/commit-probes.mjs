import assert from 'node:assert/strict';
import { writeFile } from 'node:fs/promises';
import { join } from 'node:path';

export const guestProbes = true;
export const smp = 8;
export const diskMiB = 128;
export const memoryMiB = 512;
export const timeoutSeconds = 180;

export function regionOracle(count) {
  const latest = new Map(), identities = new Set();
  const next = Array(count).fill(0);
  return {
    record(line) {
      const match = /^region (\d+) (\d+) (\S+[~_][0-9a-f]{32}) (\S+[~_][0-9a-f]{32}) (\S+[~_][0-9a-f]{32}) (\d+) (-|\d+) (\[.*\])$/.exec(line);
      assert(match, line);
      const [, index, position, env, flow, region, revision, frame, contents] = match;
      const i = Number(index), step = Number(position), version = BigInt(revision);
      assert(i < count && step <= 3, line);
      assert.equal(step, next[i]++, 'missing, duplicate or reordered step for session ' + i);
      const words = JSON.parse(contents);
      const expected = Array.from({ length: 16 }, (_, j) => i * 1000 + j + step * (step + 1) / 2);
      assert.deepEqual(words, [...expected, step], 'published words, session ' + i + ' step ' + step);
      const expectedFrame = step === 0 ? '-' : String(expected.reduce((a, b) => a + b));
      assert.equal(frame, expectedFrame, 'frame sum, session ' + i);
      const prev = latest.get(i);
      if (prev) {
        assert.deepEqual([env, flow, region], [prev.env, prev.flow, prev.region], 'session identity changed');
        assert.equal(version, prev.version + 1n, 'region publication gap or duplicate for session ' + i);
      } else {
        for (const id of [env, flow, region]) {
          assert(!identities.has(id), 'shared session object ' + id);
          identities.add(id);
        }
      }
      latest.set(i, { env, flow, region, version });
    },
    finish() { assert.deepEqual(next, Array(count).fill(4), 'missing session samples'); },
  };
}

export function sessionSequence(count) {
  return async (boot, { directory }) => {
    const spec = join(directory, 'sessions');
    await writeFile(spec, String(count));
    const oracle = regionOracle(count);
    await boot('test-session-versions', async guest => {
      for (;;) {
        const line = await guest.expectLine(/^(?:region |regions-end |.*panicked at )/, { reportMatch: false });
        guest.observe(line);
        if (line.startsWith('regions-end ')) {
          assert.match(line, new RegExp('^regions-end ' + count + ' [0-9]+$'));
          break;
        }
        oracle.record(line);
      }
      oracle.finish();
    }, { files: { 'test-sessions': spec } });
  };
}

export function checkNotifications(lines) {
  const subscriptions = new Set(), commits = new Map(), notices = new Set(), eventIds = new Map();
  const deliveries = [];
  for (const line of lines) {
    const [kind, ...args] = line.split(' ');
    if (kind === 'subscription') {
      const [reader, writer] = args;
      assert.match(args.join(' '), /^[0-3] [0-3]$/);
      assert.notEqual(reader, writer);
      assert(!subscriptions.has(args.join('/')), line);
      subscriptions.add(args.join('/'));
    } else if (kind === 'commit') {
      const [writer, turn, version] = args;
      assert.match(args.join(' '), /^[0-3] [1-3] \d+$/);
      assert(!commits.has(writer + '/' + turn), line);
      commits.set(writer + '/' + turn, version);
    } else {
      assert.equal(kind, 'notice', line);
      assert.match(args.join(' '), /^[0-3] [0-3] \d+ \d+ [0-3] [1-3] [0-9a-f]{32}$/);
      deliveries.push(args);
    }
  }
  assert.equal(subscriptions.size, 12, 'missing mutual subscription');
  assert.equal(commits.size, 12, 'missing commit');
  const revisions = new Set(Array.from(commits, ([key, version]) => key.split('/')[0] + '/' + version));
  assert.equal(revisions.size, commits.size, 'writer reused a commit revision');
  for (const [reader, writer, version, visibleVersion, author, visibleTurn, id] of deliveries) {
    const commit = writer + '/' + version, delivery = reader + '/' + commit;
    assert(revisions.has(commit), 'event revision does not identify a commit');
    assert(subscriptions.has(reader + '/' + writer), delivery);
    assert.equal(author, writer, 'wrong author in visible revision');
    assert(Number(visibleVersion) >= Number(version), 'visible revision precedes event revision');
    assert.equal(commits.get(writer + '/' + visibleTurn), visibleVersion, 'visible payload does not match visible revision');
    assert(!notices.has(delivery), 'duplicate notification ' + delivery);
    notices.add(delivery);
    if (eventIds.has(commit)) assert.equal(eventIds.get(commit), id, 'peers received different event IDs');
    eventIds.set(commit, id);
  }
  assert.equal(notices.size, 36, 'missing notifications');
  assert.equal(new Set(eventIds.values()).size, 12, 'event ID reused by different commits');
}
