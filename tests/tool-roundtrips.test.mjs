import assert from 'node:assert/strict';
import test from 'node:test';
import { cases, inspectCleanup } from './tool-roundtrips.mjs';

test('the short command must finish on its original call', () => {
  const [{recipe}] = cases('short');
  assert.equal(recipe.next().value[0], 'shell_run');
  assert.throws(() => recipe.next({state:'running'}), /running/);
});
test('deadline results must come from the original activity', () => {
  const [{recipe}] = cases('deadline');
  recipe.next();
  assert.deepEqual(recipe.next({state:'running',activity:'a'}).value, ['shell_output',['a',0,true]]);
  assert.throws(() => recipe.next({state:'completed',activity:'b'}));
});
test('independent file writes have different bytes under the same path', () => {
  const tasks = cases('file');
  const ops = tasks.map(t => { t.recipe.next(); return t.recipe.next({files:[]}).value; });
  assert.equal(ops[0][1][0], ops[1][1][0]);
  assert.notEqual(ops[0][1][1], ops[1][1][1]);
});

const id = n => 'activity_' + n.toString(16).padStart(32, '0');
test('an accepted cancellation must remain terminal on reading that job', () => {
  const [{recipe}] = cases('cancel');
  recipe.next();
  assert.deepEqual(recipe.next({activity:id(1), state:'running'}).value, ['shell_cancel',[id(1)]]);
  assert.deepEqual(recipe.next({activity:id(1), state:'cancelled'}).value, ['shell_output',[id(1),0,true]]);
  assert.throws(() => recipe.next({activity:id(1), state:'running'}), /running/);
});

test('the foreground status after background expiry is read without waiting', () => {
  const [{recipe}] = cases('lifetime');
  recipe.next();
  recipe.next({activity:id(1), state:'running'});
  recipe.next({activity:id(2), state:'running'});
  assert.deepEqual(recipe.next({activity:id(1), state:'running'}).value, ['shell_output',[id(2),0,true]]);
  assert.deepEqual(recipe.next({activity:id(2), state:'timed_out'}).value, ['shell_output',[id(1),0,false]]);
  assert.throws(() => recipe.next({activity:id(1), state:'running'}), /running/);
});

test('cleanup requires both original jobs to be gone before their lifetime', async () => {
  const ids = [id(1), id(2)];
  const task = {outcomes:ids.map(activity => ({tool:'shell_run', activity}))};
  async function check(states, ms) {
    let cursor = 0;
    const guest = { sendLine: async value => assert.equal(value, ids[cursor]), observe() {},
      expectLine: async pattern => {
        if (typeof pattern === 'string') return pattern;
        const i = cursor++;
        return 'q046 activity ' + ids[i] + ' ' + states[i] + ' ' + ms;
      } };
    await inspectCleanup(guest, [task]);
  }
  await check(['cancelled','absent'], 1800);
  await assert.rejects(check(['cancelled','waiting'], 1800), /waiting/);
  await assert.rejects(check(['cancelled','absent'], 180000), /180000/);
});
