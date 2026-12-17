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
    if (text instanceof RegExp) assert.match(r.text, text, cmd);
    else assert.equal(r.text, text, cmd);
  }
  return 'verified';
}

const cases = [
  ['line filters', [
    ["printf 'blue 4\\nred 10\\nblue 15\\n' > log; grep -h '^blue' log | awk '{print $2}' | sort -nr | head -1", '15\n'],
    ["sed -i '1s/blue/yellow/' log; rg -n 'yellow|red' log | cut -d: -f2 | tr a-z A-Z", 'YELLOW 4\nRED 10\n'],
    ["grep absent log", '', 1],
    ["sed -i 's/unfinished' log", /unterminated expression/, 1],
    ["sed -n '1p' missing", /No such file/, 2],
    ["head -1 log", 'yellow 4\n'],
    ["tail -2 log | wc -l", '2\n'],
    ["printf 'x\\nx\\ny\\n' | uniq | wc -c", '4\n'],
    ["printf 'ok\\nerr 19\\n' > a.log; printf 'err 2\\nerr 4\\n' > b.log; n=$(grep -h '^err ' *.log | wc -l); echo \"$n\"", '3\n'],
  ]],
  ['structured filters', [
    ['printf \'[{"n":3},{"n":8}]\' | jq -c \'[.[] | select(.n > 4) | .n]\'', '[8]\n'],
    ["printf '%s' '[{\"id\":\"a:5\",\"n\":8},{\"id\":\"b:3\",\"n\":5},{\"id\":\"c:7\",\"n\":2}]' | jq --indent 2 '[.[]|select(.n>3)|{id:(.id|split(\":\")[0]),n}]|sort_by(.n)|map(.id)'", '[\n  "b",\n  "a"\n]\n'],
    ["printf 'plain bytes' | gzip -c | base64 | base64 -d | gunzip -c", 'plain bytes'],
    ["printf 'key,note\\n3,\"a,b\"\\n' | csvcut -c note", 'note\n"a,b"\n'],
    ["printf '<urn:a> <urn:id> \"k7\" .\\n' | sparql 'SELECT ?id WHERE { ?s <urn:id> ?id . FILTER(CONTAINS(STR(?id), \"7\")) }'", '?id\n"k7"\n'],
  ]],
  ['pattern pipeline', [
    ["printf 'tag=29 foo\\n!tag=12 bar\\ntag=41 baz\\n' | python3 -c 'import re,sys; print(len(re.compile(r\"(?<![!])tag=(\\d+)(?= )\", re.MULTILINE).findall(sys.stdin.read())))'", '2\n'],
  ]],
  ['SQLite file state', [
    ["sqlite3 items.db 'CREATE TABLE t(k INTEGER PRIMARY KEY, v INT); CREATE INDEX it ON t(v); INSERT INTO t VALUES(1,3),(2,5);'", ''],
    ["sqlite3 items.db 'SELECT k, row_number() OVER(ORDER BY v DESC) FROM t ORDER BY k;'", '1|2\n2|1\n'],
    ["sqlite3 items.db 'BEGIN; DELETE FROM t; ROLLBACK; SELECT sum(v) FROM t;'", '8\n'],
    ["echo 'WITH w AS (SELECT v, row_number() OVER (ORDER BY v DESC) AS i FROM t) SELECT v FROM w WHERE i=1;' > q.sql; sqlite3 -readonly items.db '.read q.sql'", '5\n'],
    ["sqlite3 -readonly items.db '.tables' | head", 't\n'],
    ["sqlite3 -readonly items.db 'PRAGMA index_list(t); PRAGMA index_info(it);'", '0|it|0|c|0\n0|1|v\n'],
    ["sqlite3 -readonly items.db 'PRAGMA user_version=1;'", /readonly database/, 1],
    ["sqlite3 -readonly items.db 'WITH grouped AS (SELECT k,v,count(*) n FROM t GROUP BY k,v), ranked AS (SELECT k,v,row_number() OVER(PARTITION BY k ORDER BY n DESC, v) as i FROM grouped), counts AS (SELECT a.k,count(b.k) AS n FROM t a JOIN t b ON a.v>=b.v GROUP BY a.k) SELECT a.k,b.v,c.n FROM t a JOIN ranked b ON a.k=b.k JOIN counts c ON c.k=a.k WHERE b.i=1 ORDER BY a.k LIMIT 5;'", "1|3|1\n2|5|2\n"],
    ["sqlite3 -readonly items.db 'SELECT k,(SELECT s.v FROM t s WHERE s.k=x.k GROUP BY s.v ORDER BY count(*) DESC,s.v LIMIT 1),(SELECT count(*) FROM t y WHERE y.v<=x.v) FROM (SELECT k,v FROM t WHERE v>=(SELECT min(v) FROM t)) x ORDER BY k LIMIT 5;'", "1|3|1\n2|5|2\n"],
    [`sqlite3 -readonly items.db '${'SELECT ('.repeat(40)}SELECT 1${')'.repeat(40)};'`, /native stack limit reached/, 1],
    ["sqlite3 -readonly items.db 'SELECT sum(v) FROM t;'", '8\n'],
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
