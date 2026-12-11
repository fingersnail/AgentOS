import assert from 'node:assert/strict';
import test from 'node:test';
import { withGuestModel } from './guest-model.mjs';
import { readOutput } from './scenarios/tool-long-output.mjs';

test('provider holds a complete HTTP request until every required stream has arrived', async () => {
  const gate = Promise.withResolvers(), first = Promise.withResolvers();
  const seen = [];
  await withGuestModel(body => {
    seen.push(body.messages[0].content);
    if (seen.length === 1) first.resolve();
    if (seen.length === 2) gate.resolve();
    return {text:body.messages[0].content};
  }, async (_, port) => {
    const send = content => fetch('http://127.0.0.1:' + port + '/v1/chat/completions', {
      method:'POST', body:JSON.stringify({model:'mock', messages:[{role:'user',content}]}),
    }).then(r => r.json()).then(body => body.choices[0].message.content);
    let replied = false;
    const one = send('one').then(reply => { replied = true; return reply; });
    await first.promise;
    assert.equal(replied, false);
    assert.deepEqual(await Promise.all([one, send('two')]), ['one','two']);
    assert.deepEqual(seen, ['one','two']);
  }, {beforeReply:() => gate.promise});
});

test('reads every shell byte across uneven pages and rejects missing data or repeated offsets', () => {
  const activity = 'activity_' + 'a'.repeat(32);
  const data = Array.from({length:8192}, (_, i) => i.toString(16).padStart(4,'0')).join('');
  const page = (offset, end) => ({activity, offset, next_offset:end, truncated:end < data.length,
    text:data.slice(offset,end), state:'completed', total_bytes:data.length, exit_code:0});
  const reader = readOutput();
  assert.equal(reader.next().value[0], 'shell_run');
  assert.deepEqual(reader.next(page(0, 523)).value, ['shell_output',[activity,523,true]]);
  assert.deepEqual(reader.next(page(523, data.length)), {done:true,value:'已读完 32768 字节'});
  for (const bad of [page(1, 32), {...page(0, 8), text:'ffffffff'}, {...page(0, 8), truncated:false}]) {
    const recipe = readOutput();
    recipe.next();
    assert.throws(() => recipe.next(bad));
  }
});
