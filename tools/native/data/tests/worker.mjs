// Public data commands in actual AgentOS worker activities.
import assert from 'node:assert/strict';
import { resolve } from 'node:path';
import { fixedBatch } from '../../../../tests/fixed-chat.mjs';
import { runScenario } from '../../../../tests/qemu.mjs';

function* check(commands) {
  for (const [cmd, text, status = 0] of commands) {
    console.log('native_run',cmd);
    const r = yield ['native_run', [cmd, '/', 'once', 30000, 30000]];
    assert.equal(r.state, 'completed', cmd);
    assert.equal(r.exit_code, status, cmd + ' returned ' + JSON.stringify(r.text));
    assert.equal(r.text, text, cmd);
  }
  return 'verified';
}

const cases = [
  ['line filters', [
    ["printf 'blue 4\\nred 10\\nblue 15\\n' > log; grep -h '^blue' log | awk '{print $2}' | sort -nr | head -1", '15\n'],
    ["sed -i '1s/blue/yellow/' log; rg -n 'yellow|red' log | cut -d: -f2 | tr a-z A-Z", 'YELLOW 4\nRED 10\n'],
    ["grep absent log", '', 1],
    ["tail -2 log | wc -l", '2\n'],
    ["printf 'x\\nx\\ny\\n' | uniq | wc -c", '4\n'],
  ]],
  ['structured filters', [
    ['printf \'[{"n":3},{"n":8}]\' | jq -c \'[.[] | select(.n > 4) | .n]\'', '[8]\n'],
    ["printf 'plain bytes' | gzip -c | base64 | base64 -d | gunzip -c", 'plain bytes'],
    ["printf 'key,note\\n3,\"a,b\"\\n' | csvcut -c note", 'note\n"a,b"\n'],
    ["printf '<urn:a> <urn:id> \"k7\" .\\n' | sparql 'SELECT ?id WHERE { ?s <urn:id> ?id . FILTER(CONTAINS(STR(?id), \"7\")) }'", '?id\n"k7"\n'],
  ]],
  ['SQLite file state', [
    ["sqlite3 items.db 'CREATE TABLE t(k INTEGER PRIMARY KEY, v INT); CREATE INDEX it ON t(v); INSERT INTO t VALUES(1,3),(2,5);'", ''],
    ["sqlite3 items.db 'SELECT k, row_number() OVER(ORDER BY v DESC) FROM t ORDER BY k;'", '1|2\n2|1\n'],
    ["sqlite3 items.db 'BEGIN; DELETE FROM t; ROLLBACK; SELECT sum(v) FROM t;'", '8\n'],
  ]],
];
const chosen = process.argv[3] === undefined ? cases : [cases[Number(process.argv[3])]];
const tasks = chosen.map(([title, commands]) => ({title, recipe: check(commands), expected: 'verified'}));
assert(!process.env.AGENT_OS_TOOL_VOLUME && !process.env.AGENT_OS_LINUX_TOOLS);
await runScenario('native-tools', {
  network: true, memoryMiB: 1024, diskMiB: 128, smp: 2, accel: 'kvm',
  runSequence: boot => fixedBatch(boot, tasks, {
    files: {},
    afterGateway: (_guest, rows) => assert.deepEqual(rows.map(r => r.outcomes.length), chosen.map(c => c[1].length)),
  }),
}, {
  cwd: process.cwd(), runner: resolve('tools/run-qemu.sh'), kernel: resolve(process.argv[2]),
  timeoutMs: 120000, onEvidence: (_phase, kind, text) => {
    if (kind === 'answer') console.log(text);
  },
});
console.log('verified native data commands on AgentOS');
