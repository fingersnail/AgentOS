import test from 'node:test';
import assert from 'node:assert/strict';
import { access, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { createHash } from 'node:crypto';
import { once } from 'node:events';
import { setTimeout as delay } from 'node:timers/promises';
import { Worker } from 'node:worker_threads';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { gateway, gatewayBatch, mechanisms, reassignmentCauses, toolAudit } from './q1/guest.mjs';
import { vcpuWindow } from './q1/vcpu-window.mjs';
import { sendAttachmentChunks } from '../components/webgw/assets/attachments.mjs';

test('a replacement inherits only an observed failure of its previous input', () => {
  const handoff = (message, input) => ({kind:'handoff', message, input});
  const failure = (message, input, reason) => ({kind:'failure', message, input, reason});
  const records = [
    handoff('a','a1'), handoff('b','b1'), failure('a','a1','Transport'),
    failure('b','a1','OutputLimit'), handoff('a','a1'), handoff('b','b2'), handoff('a','a2'),
    failure('a','a1','OutputLimit'), failure('a','a2','private 内部/path'),
    handoff('a','a3'), failure('a','a3','Transport'), failure('a','a3','ContentFiltered'),
    handoff('a','a4'),
  ];
  assert.deepEqual(reassignmentCauses(records), [
    {message:'b', previous_input:'b1', input:'b2', cause:'unknown'},
    {message:'a', previous_input:'a1', input:'a2', cause:'transport'},
    {message:'a', previous_input:'a2', input:'a3', cause:'unknown'},
    {message:'a', previous_input:'a3', input:'a4', cause:'unknown'},
  ]);
});

test('inspection uses all 128 bits of the retired input when attributing a cancellation', () => {
  const random = (1n << 120n) + 1n;
  const old = 'web-input_' + random.toString(16).padStart(32, '0');
  const inspection = id => 'm4 demo {"kind":"inspection-message","subject":"m","gap":{"Reassign":' +
    '[{"kind":"web-input","random":' + id + '},"Activity has been canceled"]}}';
  for (const [observed, cause] of [[random, 'activity_cancelled'], [random + 1n, 'unknown']]) {
    const serial = ['m4 demo ' + JSON.stringify({kind:'handoff', message:'m', input:old}),
      inspection(observed), 'm4 demo {"kind":"handoff","message":"m","input":"new"}'];
    assert.deepEqual(reassignmentCauses(serial.map(line => JSON.parse(line.slice(8))), serial),
      [{message:'m', previous_input:old, input:'new', cause}]);
  }
});

test('a retired vCPU preserves its process boundary and records the missing thread', { skip: process.platform !== 'linux' }, async t => {
  const directory = await mkdtemp(join(tmpdir(), 'q1-vcpu-retired-'));
  t.after(() => rm(directory, { recursive: true, force: true }));
  const worker = new Worker(`
    const { parentPort } = require('node:worker_threads');
    const tid = Number(require('node:fs').readlinkSync('/proc/thread-self').split('/').at(-1));
    parentPort.postMessage(tid);
    parentPort.on('message', () => parentPort.close());`, { eval: true });
  t.after(() => worker.terminate());
  const [tid] = await once(worker, 'message');
  const sample = await vcpuWindow({ Q1_USAGE: join(directory, 'usage.json'), Q1_FIXED_DIVERGENCES: directory }, 1, async () => [tid]);
  sample('start');
  const start = JSON.parse(await readFile(join(directory, 'vcpu-start.json'), 'utf8'));
  assert.ok(start.start.threads[tid]);
  assert.equal(start.end, undefined);
  const exited = once(worker, 'exit');
  worker.postMessage('exit');
  await exited;
  // Node can emit exit before Linux removes the worker's schedstat.
  const deadline = Date.now() + 5000;
  while (await access(`/proc/${tid}/schedstat`).then(() => true, error => {
    if (error.code !== 'ENOENT') throw error;
    return false;
  })) {
    assert.ok(Date.now() < deadline, 'worker TID still present');
    await delay(5);
  }
  sample('end');
  const result = JSON.parse(await readFile(join(directory, 'vcpu-window.json'), 'utf8'));
  assert.equal(result.start.qemu.start_ticks, result.end.qemu.start_ticks);
  assert.ok(result.start.threads[tid]);
  assert.deepEqual(result.end.threads, {});
  assert.match(result.end.thread_errors[tid], /ENOENT/);
});

test('both workload boundaries sample the TIDs reported by QMP', { skip: process.platform !== 'linux' }, async t => {
  const directory = await mkdtemp(join(tmpdir(), 'q1-vcpu-'));
  t.after(() => rm(directory, { recursive: true, force: true }));
  const env = { Q1_USAGE: join(directory, 'usage.json') };
  const file = join(directory, 'vcpu-window.json');
  let queries = 0;
  const sample = await vcpuWindow(env, 1, async () => {
    queries++;
    return [process.pid];
  });
  sample('start');
  sample('end');
  const window = JSON.parse(await readFile(file, 'utf8'));
  assert.equal(queries, 1);
  for (const boundary of [window.start, window.end]) {
    assert.deepEqual(Object.keys(boundary.threads), [String(process.pid)]);
    assert.ok(boundary.qemu.rss_bytes > 0);
    assert.ok(window.peak_rss_bytes >= boundary.qemu.rss_bytes);
    assert.ok(Number.isSafeInteger(boundary.qemu.user_ticks));
    assert.equal(boundary.qemu.start_ticks, window.start.qemu.start_ticks);
    assert.equal(boundary.threads[process.pid].length, 2);
    assert.ok(boundary.threads[process.pid].every(n => Number.isSafeInteger(n) && n >= 0));
  }
  const invalid = await vcpuWindow(env, 2, async () => [process.pid, process.pid]);
  invalid('start');
  invalid('end');
  const partial = JSON.parse(await readFile(file, 'utf8'));
  assert.deepEqual(partial.end.threads, {});
  assert.match(partial.reason, /expected vCPUs/);
});

test('Q1 measures the reply to the correct original when two complete in reverse order', async () => {
  const a = 'message_' + 'a'.repeat(32), b = 'message_' + 'b'.repeat(32);
  const events = [{ type: 'ready' }, { type: 'original', text: 'A', message: a },
    { type: 'original', text: 'B', message: b }, { type: 'result', request: 2, values: [] },
    { type: 'projection', message: b, kind: 'reply', text: 'second' },
    { type: 'projection', message: a, kind: 'progress', text: 'wait' },
    { type: 'projection', message: a, kind: 'reply', text: 'first' },
    { type: 'result', request: 1, values: [] }];
  const sent = [];
  const rows = await gateway({ send: s => sent.push(JSON.parse(s)), receive: () => JSON.stringify(events.shift()) },
    [{ id: 0, prompt: 'A' }, { id: 1, prompt: 'B' }]);
  assert.deepEqual(rows.map(r => [r.message, r.reply]), [[a, 'first'], [b, 'second']]);
  assert.deepEqual(sent.map(r => r.request), [1, 2]);
  const trace = [{ kind: 'handoff', message: a, input: 'input' },
    { kind: 'tool', tool: 'stream.submit', success: true }];
  assert.equal(mechanisms(trace, a, 1, true).segments, 1);
  assert.equal(mechanisms(trace, a, 2, true).segments, null);
  assert.equal(mechanisms(trace, a, 1, true).rebinds, null);
  trace.push({ kind: 'task-mechanisms', input: 'input', code_missing: 2 });
  assert.equal(mechanisms(trace, a, 2, true).code_missing, 2);
  trace.push({kind:'handoff', message:a, input:'second'},
    {kind:'task-mechanisms', input:'second', code_missing:3},
    {kind:'model', message:a, request:'q', role:'worker'},
    {kind:'model', message:a, request:'q', role:'worker'},
    {kind:'model', message:b, request:'other', role:'router'},
    {kind:'tool', input:'second', tool:'work.compute', success:true});
  const measured = mechanisms(trace, a, 2, true);
  assert.equal(measured.code_missing, 5);
  assert.deepEqual(measured.calls_by_role, {worker:1});
  assert.equal(measured.completed_computations, 1);
});

test('tool audit separates overlapping inputs and retains only equality labels', () => {
  const record = (input, kind, args = {}) => ({message: 'a', input, kind, ...args});
  const error = {tool: 'private name', success: false, detail: 'private error'};
  const audit = toolAudit([record('x', 'model'), record('y', 'model'),
    record('x', 'tool-call', error), record('y', 'tool', error),
    {...record('x', 'tool', error), message: 'b'}, record('x', 'tool', error)], 'a', false);
  assert.deepEqual(audit, {serial_complete: false, inputs: [
    [{kind: 'request'}, {kind: 'tool-call', tool_id: 1},
      {kind: 'tool', tool_id: 1, success: false, error_prefix_id: 2}],
    [{kind: 'request'}, {kind: 'tool', tool_id: 1, success: false, error_prefix_id: 2}]]});
});

test('native dispatch is bound by the observed OS ticket, once and across worker flushes', () => {
  const job = {kind:'native-dispatch', activity:'one', command_sha256:'digest', events:[{id:7}], complete:true};
  const reply = {kind:'tool', input:'x', message:'m', tool:'native_run', success:true,
    native_activity:'one', native_coordinate:[2,3]};
  const other = {...job, activity:'two'};
  const read = rows => toolAudit(rows, 'm', true).native_dispatch;
  assert.deepEqual(read([reply, other, job]), {complete:true, jobs:[
    {coordinate:[2,3], activity:'one', command_sha256:'digest', events:[{id:7}]}]});
  const directory_times = {v:1, complete:true, listings:[{call:7}]};
  const proof = read([reply, {...other, directory_times:{v:0}}, {...job, directory_times}]);
  assert.deepEqual(proof.jobs[0], {...read([job, reply]).jobs[0], directory_times});
  assert.deepEqual(read([job, reply, {...job, directory_times}]).jobs, []);
  for (const rows of [[other,reply],[job,job,reply],[job,reply,reply],[{...job,complete:false},reply]]) {
    assert.equal(read(rows).complete,false);
  }
  assert.equal(read([reply]), undefined);
});

test('native dispatch orders terminal controls on one ticket before and after completion', () => {
  const job = {kind:'native-dispatch', activity:'one', command_sha256:'src', events:[], complete:true};
  const reply = {kind:'tool', input:'x', message:'m', tool:'native_run', success:true,
    native_activity:'one', native_coordinate:[1,0], state:'running', exit_code:null};
  const poll = {...job, control_number:1, control_pending:true, command_sha256:'poll'};
  const join = {...job, control_number:2, control_pending:false, command_sha256:'join'};
  const replies = [reply,{...reply,native_coordinate:[2,0]},
    {...reply,native_coordinate:[3,0],state:'completed',exit_code:7}];
  const read = rows => toolAudit([...replies, ...rows], 'm', true).native_dispatch;
  const audit = read([join, poll, job]);
  assert.equal(audit.complete,true);
  assert.deepEqual(audit.jobs.map(j=>j.command_sha256), ['src','poll','join']);
  assert.equal(audit.jobs[1].control_pending,true);
  assert.equal(audit.jobs[1].process_exit,null);
  assert.equal(audit.jobs[2].process_exit,7);
  for (const rows of [[job,poll,poll,join],[job,join],[job,poll,join,{...join,control_number:3}]]) {
    assert.equal(read(rows).complete,false);
  }
});

test('native dispatch retains distinct child stacks without granting linear coverage', () => {
  const job = {kind:'native-dispatch', activity:'pidtest', command_sha256:'src', events:[], complete:true};
  const reply = {kind:'tool', input:'x', message:'m', tool:'native_run', success:true,
    native_activity:'pidtest', native_coordinate:[4,0]};
  const child = {...job, child_pid:2, events:[{id:1}]};
  const read = rows => toolAudit([reply,...rows,{...job,child_pids:[2]}], 'm', true);
  assert.equal(read([child]).native_dispatch.complete,false);
  assert.deepEqual(read([child]).native_children,[{activity:'pidtest',coordinate:[4,0],complete:true,
    pids:[2],children:[{pid:2,events:[{id:1}],complete:true}]}]);
  const closed = read([{...child, detached:true, complete:false}]).native_children[0];
  assert.equal(closed.complete, false);
  assert.equal(closed.children[0].detached, true);
  for (const rows of [[],[child,child],[{...child,activity:'other'}],[{...child,complete:false}]]) {
    assert.equal(read(rows).native_children[0].complete,false);
  }
});

test('quality tool receipts retain safe argument lengths and process results', () => {
  const common = {message: 'a', input: 'b', tool: 'shell_run'};
  const events = [{...common, kind: 'tool-call', arguments: [['text', 18]]},
    {...common, kind: 'tool', success: true, state: 'completed', exit_code: 127,
      truncated: false, error_class: 'process_exit', text: 'private output'}];
  assert.deepEqual(toolAudit(events, 'a', true).inputs[0], [
    {kind: 'tool-call', tool_id: 1, tool: 'shell_run', arguments: [['text', 18]]},
    {kind: 'tool', tool_id: 1, tool: 'shell_run', success: true, state: 'completed',
      exit_code: 127, truncated: false, error_class: 'process_exit'}]);
});

test('file delivery ends after the final pinned byte is received', async () => {
  const message = 'message_' + 'c'.repeat(32), input = 'web-input_' + '1'.repeat(32);
  const file = 'app/result';
  const frames = [{type:'ready'}, {type:'original', message, text:'run'},
    {type:'result',request:1,values:[]}, {type:'projection',kind:'reply',message,text:'complete'}];
  const result = (request, values) => ({type:'result',request,values});
  const chunk = (bytes, owner) => [{kind:'u64',value:'3'}, {kind:'bytes',value:bytes}, {kind:'object',value:owner}];
  async function run(lastOwner) {
    const received = [...frames], requests = [], boundaries = [];
    const socket = {
      send(raw) {
        const {request, command} = JSON.parse(raw);
        requests.push(command);
        if (command.type === 'files') received.push(result(request, [{kind:'text',value:file}]));
        if (command.type === 'export') received.push(result(request, command.offset ?
          chunk([0xff], lastOwner) : chunk([0,1], input)));
      },
      receive() { return JSON.stringify(received.shift()); }
    };
    const [row] = await gateway(socket, [{id:0,prompt:'run',delivery_path:file}], null,
      which => boundaries.push([which, requests.length, received.length]));
    assert.deepEqual(boundaries.at(-1), ['end',4,0]);
    assert.deepEqual(requests.slice(2).map(r => r.offset), [0,2]);
    assert.equal(row.file.base64, 'AAH/');
    assert.equal(row.file.input, input);
    assert.equal(row.file.bytes, 3);
  }
  await run(input);
  await assert.rejects(run('web-input_' + '2'.repeat(32)), /inconsistent gateway file export/);
});


test('a real model stop exports only the declared files of its completed reply', async t => {
  const stops = await mkdtemp(join(tmpdir(), 'q1-model-stops-'));
  t.after(() => rm(stops, {recursive: true, force: true}));
  const message = 'message_' + 'a'.repeat(32), owner = 'web-input_' + 'b'.repeat(32);
  const file = 'app/hello.txt', answer = 'The result is in hello.txt.';
  const digest = createHash('sha256').update(answer).digest('hex');
  await writeFile(join(stops, '0-' + digest), '');

  async function run(reply, declared, commands, receipts = stops) {
    const events = [{type:'ready'}, {type:'original', message, text:'go'},
      {type:'result',request:1,values:[]}, {type:'projection',kind:'reply',message,text:reply}];
    const socket = {
      send(raw) {
        const {request, command} = JSON.parse(raw);
        commands.push(command.type);
        if (command.type === 'files')
          events.push({type:'result',request,values:declared.map(value => ({kind:'text',value}))});
        if (command.type === 'export')
          events.push({type:'result',request,values:[{kind:'u64',value:'1'},
            {kind:'bytes',value:[65]}, {kind:'object',value:owner}]});
      },
      receive() { return JSON.stringify(events.shift()); }
    };
    const [row] = await gateway(socket, [{id:0,prompt:'go',delivery_path:file,model_stops:receipts}]);
    return row;
  }
  const normal = [];
  assert.equal((await run(answer, [file], normal)).file.base64, 'QQ==');
  assert.deepEqual(normal, ['message','files','export']);
  const missing = [];
  await assert.rejects(run(answer, [], missing), /manifest differs/);
  assert.deepEqual(missing, ['message','files']);
  assert.equal((await run(answer, [file, 'app/intermediate'], [])).file.base64, 'QQ==');
  const interrupted = [];
  await assert.rejects(run('partial reply', [file], interrupted), /lacks a completed model stop/);
  assert.deepEqual(interrupted, ['message']);
  const commands = [];
  const failed = await run(answer, [file], commands, null);
  assert.match(failed.script_error, /scripted completion/);
  assert.equal(failed.file, undefined);
  assert.deepEqual(commands, ['message']);
});

test('one failed scripted final preserves its clock and lets its peer export', async () => {
  const path = 'app/output';
  const tasks = ['first', 'second'].map((prompt, id) => ({id, prompt, delivery_path: path}));
  const messages = tasks.map(t => 'message_' + String(t.id).padStart(32, '0'));
  const replies = ['fixture worker ended', 'complete'];
  const events = [], commands = [], checkpoints = [];
  const socket = {
    send(wire) {
      const {request, command} = JSON.parse(wire);
      commands.push(command);
      let values = [];
      if (command.type === 'message') {
        const index = tasks.findIndex(t => t.prompt === command.text);
        events.push({type: 'original', message: messages[index], text: command.text},
          {type: 'projection', kind: 'reply', message: messages[index], text: replies[index]});
      } else if (command.type === 'files') {
        values = [{kind: 'text', value: path}];
      } else {
        assert.equal(command.type, 'export');
        values = [{kind: 'u64', value: 1}, {kind: 'bytes', value: [42]},
          {kind: 'object', value: 'web-input_' + '0'.repeat(32)}];
      }
      events.push({type: 'result', request, values});
    },
    receive() {
      assert.ok(events.length);
      return JSON.stringify(events.shift());
    },
  };
  const [failed, ok] = await gatewayBatch(socket, tasks, 0, rows => checkpoints.push(structuredClone(rows)));
  assert.equal(failed.message, messages[0]);
  assert.equal(failed.reply, replies[0]);
  assert.match(failed.script_error, /without the scripted completion/);
  assert.ok(failed.end_ns >= failed.start_ns);
  assert.equal(failed.file, undefined);
  assert.ok(checkpoints.some(([first, second]) => first.script_error && second.reply === null));
  assert.equal(ok.reply, 'complete');
  assert.equal(ok.file.base64, 'Kg==');
  assert.equal(ok.script_error, undefined);
  assert.deepEqual(commands.filter(c => c.type !== 'message').map(c => [c.type, c.message]),
    [['files', messages[1]], ['export', messages[1]]]);
});

test('the browser reserves an upload before overlapping chunks and waits for the last acknowledgement', async () => {
  const bytes = Buffer.alloc(5 * 1024 * 1024 + 23, 41);
  const files = [{path:'app/input', blob:new Blob([bytes])}];
  let accepted = false, received = 0, outstanding = 0, peak = 0;
  await sendAttachmentChunks(9, files, async chunk => {
    assert.equal(chunk.upload, 9);
    assert.equal(chunk.offset, received);
    assert.ok(!received || accepted);
    const data = Buffer.from(chunk.data, 'base64');
    assert.deepEqual(data, bytes.subarray(received, received + data.length));
    received += data.length;
    peak = Math.max(peak, ++outstanding);
    await new Promise(resolve => setImmediate(resolve));
    outstanding--;
    accepted = true;
  });
  assert.equal(received, bytes.length);
  assert.equal(outstanding, 0);
  assert.ok(peak > 1);
  let attempts = 0;
  await assert.rejects(sendAttachmentChunks(10, files, async () => {
    attempts++;
    throw new Error('reservation rejected');
  }), /reservation rejected/);
  assert.equal(attempts, 1);
});

test('multipart replay overlaps acknowledged chunks and sends the message only after all bytes arrive', async () => {
  const bytes = Buffer.alloc(9 * 1024 * 1024 + 37, 43);
  const tasks = [{id: 0, prompt: 'upload the original file', attachments: [{path: 'app/input', bytes}]}];
  const message = 'message_' + '1'.repeat(32);
  const chunks = [], events = [];
  let offset = 0, peak = 0;
  const socket = {
    send(wire) {
      const {request, command} = JSON.parse(wire);
      if (command.type === 'attachment_chunk') {
        const data = Buffer.from(command.data, 'base64');
        assert.equal(command.offset, offset);
        assert.deepEqual(data, bytes.subarray(offset, offset + data.length));
        offset += data.length;
        chunks.push(request);
        peak = Math.max(peak, chunks.length);
        return;
      }
      assert.equal(command.type, 'message');
      assert.equal(chunks.length, 0);
      assert.equal(offset, bytes.length);
      events.push({type: 'result', request, values: []}, {type: 'original', text: tasks[0].prompt, message},
        {type: 'projection', kind: 'reply', message, text: 'complete'});
    },
    async receive() {
      if (chunks.length) return JSON.stringify({type: 'result', request: chunks.pop(), values: []});
      assert.ok(events.length);
      return JSON.stringify(events.shift());
    },
  };
  const [row] = await gatewayBatch(socket, tasks, 0);
  assert.equal(row.reply, 'complete');
  assert.ok(peak > 1, 'the sender waited for every 32 KiB acknowledgement');
});

test('queued multipart upload waits for the preceding message acknowledgement', async () => {
  const path = 'app/账本';
  const first = new Uint8Array(32769);
  const overhead = 256 + Buffer.byteLength(path);
  // The data alone would fit. Including the two UTF-8 paths and draft
  // headers puts this pair exactly one byte over the guest staging limit.
  const second = new Uint8Array(64 * 1024 * 1024 - first.length - 2 * overhead + 1);
  const tasks = [first, second].map((bytes, id) => ({
    id, prompt: String(id), attachments: [{path, bytes}],
  }));
  const pending = [];
  const message = 'message_' + '0'.repeat(32);
  let firstAccepted = false, firstBytes = 0, rejection, saved;
  const socket = {
    send(wire) {
      const {request, command} = JSON.parse(wire);
      if (command.type === 'message') {
        assert.equal(command.upload.id, 1);
        assert.equal(firstBytes, first.length);
        pending.push({type: 'result', request, values: [], acceptsFirst: true});
        pending.push({type: 'original', text: tasks[0].prompt, message});
      } else if (command.type === 'discard_upload') {
        assert.equal(command.upload, 2);
        pending.push({type: 'result', request, values: []},
          {type: 'projection', kind: 'reply', text: 'peer finished', message});
      } else if (command.upload === 1) {
        assert.equal(command.offset, firstBytes);
        firstBytes += Buffer.from(command.data, 'base64').length;
        pending.push({type: 'result', request, values: []});
      } else {
        assert.equal(command.upload, 2);
        assert.equal(firstAccepted, true);
        assert.equal(command.offset, 0);
        rejection = {type: 'error', request, reason: '附件暂存空间不足'};
        pending.push(rejection);
      }
    },
    async receive() {
      const event = pending.shift();
      assert.ok(event);
      if (event.acceptsFirst) firstAccepted = true;
      return JSON.stringify(event);
    },
  };
  const [peer, failed] = await gatewayBatch(socket, tasks, 0, rows => { saved = structuredClone(rows); });
  assert.equal(peer.reply, 'peer finished');
  assert.equal(failed.reply, null);
  assert.equal(pending.length, 0);
  assert.equal(saved[0].upload_error, undefined);
  assert.deepEqual(saved[1].upload_error, {
    request: rejection.request, command: 'attachment_chunk', reason: rejection.reason,
  });
});

test('an invalid exported chunk fails only its handoff and an unknown rejection still aborts', async () => {
  const path = 'app/result';
  const tasks = ['bad', 'good'].map((prompt, id) => ({id, prompt, delivery_path: path}));
  const message = id => 'message_' + String(id).repeat(32);
  const events = [];
  const socket = {
    send(wire) {
      const {command, request} = JSON.parse(wire);
      let values = [];
      if (command.type === 'message') {
        const id = tasks.findIndex(t => t.prompt === command.text);
        events.push({type: 'original', message: message(id), text: command.text},
          {type: 'projection', kind: 'reply', message: message(id), text: 'complete'});
      } else if (command.type === 'files') {
        values = [{kind: 'text', value: path}];
      } else {
        assert.equal(command.type, 'export');
        values = [{kind: 'u64', value: 1}, {kind: 'bytes', value: command.message === message(0) ? [] : [65]},
          {kind: 'object', value: 'web-input_' + '1'.repeat(32)}];
      }
      events.push({type: 'result', request, values});
    },
    receive() { assert.ok(events.length); return JSON.stringify(events.shift()); },
  };
  const [bad, good] = await gatewayBatch(socket, tasks, 0);
  assert.equal(bad.delivery_error, 'invalid gateway export result');
  assert.equal(bad.file, undefined);
  assert.equal(good.file.base64, 'QQ==');
  events.push({type: 'error', request: 9000});
  await assert.rejects(gatewayBatch(socket, tasks, 0), /uncorrelated/);
});
