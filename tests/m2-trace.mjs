import assert from 'node:assert/strict';

export async function readTrace(guest, name) {
  const prefix = 'm2 ' + name + ' ';
  const match = new RegExp('^' + prefix);
  const records = [];
  for (;;) {
    const line = (await guest.expectLine(match)).slice(prefix.length);
    if (line === 'end') return records;
    const record = JSON.parse(line);
    identifier(record.kind, 'record.kind');
    assert.match(record.time_ns, /^(0|[1-9]\d*)$/, 'time_ns must be decimal nanoseconds');
    records.push(record);
  }
}

export function one(records, kind) {
  const found = records.filter(r => r.kind === kind);
  assert.equal(found.length, 1, `expected one ${kind}, observed ${found.length}`);
  return found[0];
}

export function identifier(value, field) {
  assert(typeof value === 'string' && value.trim().length, `missing ${field}`);
  return value;
}

export function same(left, right, ...fields) {
  for (const field of fields) {
    assert(Object.hasOwn(left, field) && Object.hasOwn(right, field), `missing ${field}`);
    assert.deepEqual(right[field], left[field], field);
  }
}

export function ordered(records, ...stages) {
  for (let i = 1; i < stages.length; i++) {
    assert(records.indexOf(stages[i - 1]) < records.indexOf(stages[i]),
      `expected ${stages[i - 1].kind} before ${stages[i].kind}`);
  }
}

export function bytes(value) {
  assert(Array.isArray(value) && value.length > 0 && value.every(n => Number.isInteger(n) && n >= 0 && n <= 255),
    'expected nonempty bytes');
  return value;
}
