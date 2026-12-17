import assert from 'node:assert/strict';

// The installed worker is the same across these fixtures. Each case specifies
// the environment for its own deliverable, independently of candidate selection.
export function fixedAssignment(request, role, {environment, outputs}, onSelect) {
  assert(['program', 'compute', 'general'].includes(environment));
  const input = request.messages.filter(m => m.role === 'user').map(m => m.content).join('\n');
  const roster = input.match(/(?:分工与积压|Assignment and backlog|Worker and Backlog)\n([^\n]+)/);
  assert(roster, 'coordinator needs the offered roster');
  const candidate = JSON.parse(roster[1]).find(row => /统计|分析|statistics|analyst|analyzes input/i.test(row.responsibility));
  assert(Number.isSafeInteger(candidate?.number) && candidate.number > 0, 'missing numbered statistics worker');
  onSelect?.(candidate.recipient);
  const delivery = outputs ? {environment, outputs} : {environment};
  if (role === 'steward') return {...delivery, candidates:[candidate.number]};
  assert.equal(role, 'router');
  return {...delivery, choice:candidate.number, reason:'从分工表选取此次验收使用的承接者。'};
}
