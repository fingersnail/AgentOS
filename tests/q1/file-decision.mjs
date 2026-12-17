import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {nextRead,shellPage,shellPageBytes,waitId} from './shell-continuation.mjs';
import {assertListingRegistration,listingReceipt} from './listing-preview.mjs';

const organizationPreviewRound = '7403bce007c22fa53874d64ddfa94b19e1fbf54d85cf997d85805d16d4a83d59';

function previewReceipt(bytes, expected, now) {
  const digest = data => createHash('sha256').update(data).digest('hex');
  const sha = digest(bytes);
  if (!expected.clock) {
    assert.equal(sha,expected.preview_sha256,'recorded shell preview digest');
    return {preview_sha256:sha};
  }
  const {field,offset,recorded} = expected.clock;
  const end = offset + recorded.length;
  const observed = bytes.subarray(offset,end).toString('utf8');
  assert(/^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z$/.test(observed),'invalid UTC timestamp in shell output');
  const instant = Date.parse(observed);
  assert(Number.isFinite(instant) && new Date(instant).toISOString() === observed.slice(0,-1)+'.000Z',
    'invalid UTC calendar date in shell output');
  assert(instant >= now - 7200_000 && instant <= now + 60_000,'UTC timestamp outside the replay window');
  const reconstructed = Buffer.concat([bytes.subarray(0,offset),Buffer.from(recorded),bytes.subarray(end)]);
  assert.equal(digest(reconstructed),expected.preview_sha256,'recorded shell preview differs outside '+field);
  return {preview_sha256:sha,recorded_preview_sha256:expected.preview_sha256,field,recorded,observed};
}

// The worker's missing_delivery hook appends a user segment, sometimes
// without retaining the preceding assistant stop in its context.
function deliveryFeedback(item) {
  if (item?.role !== 'user' || typeof item.content !== 'string') return;
  const text = item.content;
  if (/^请先在委托环境中交付声明的文件 \/[\s\S]*。$/u.test(text)
      || /^Please deliver the declared file \/[\s\S]* first in the entrusted environment\.$/u.test(text)) return 'missing_ordinary_path';
  if (/^计算交付尚缺少文件 \[.*\]。调用 work\.run_file，以 r8 返回 work_result 中写出的字节数。$/u.test(text)
      || /^The delivery calculation is missing the file \[.*\]\. Call work\.run_file to return the number of bytes written in work_result as r8\.$/u.test(text))
    return 'missing_computed_file';
  if (text === '先调用 work.declare_delivery 判定是否需要在输入数据上计算结果。'
      || text === 'First call work.declare_delivery to determine whether to compute the result on the input data.') return 'undeclared_delivery';
  if (text === '请先调用计算接口。数值用 work.compute 返回，文件用 work.run_file 从本次运行的 work_result 区域导出。'
      || text === 'Please call the compute interface first. The numerical value is returned by work.compute, and the file is exported from the work_result area using work.run_file.')
    return 'missing_computation';
}

// Encode the recorded logical turn using the worker's actual bound tool schema.
export function fileDecision(plans, wire, model, begin, now = Date.now(), checkpoints, diagnose = false) {
  const source = JSON.parse(wire);
  const body = {...source, model, temperature:0, stream_options:{...source.stream_options,include_usage:true}};
  delete body.top_p;
  delete body.top_k;
  assert.equal(body.stream,true);
  const messages = body.messages;
  const marker = /(?:委托输入 |Delegate input )(web-input_[a-f0-9]{32})(?:，原消息 |, original message )(message_[a-f0-9]{32})/;
  const start = messages.findLastIndex(m => m.role === 'user' && marker.test(m.content) && /任务 \d+（[a-z0-9-]+）/.test(m.content));
  assert(start >= 0, 'v2 expected a named worker assignment');
  const assignment = messages[start].content;
  const [,input,message] = assignment.match(marker);
  const [,index,task] = assignment.match(/任务 (\d+)（([a-z0-9-]+)）/);
  const lane = Number(index);
  const plan = plans[task];
  assert.equal(plan?.version, 'file-interface-v2');
  if (plan.final_tool_reply) {
    assert.equal(plan.final_tool_reply, true);
    assert(plan.sha256 && process.env.AGENT_OS_D77_SCRIPT_SHA256 === plan.sha256,
      'final tool reply differs from the registered D77 script');
  }
  const screenProbe = task === 'zork-first-screen' && plan.probe === 'Q544-post-deadline-read';
  let screenActivity;
  if (task === 'log-summary' && plan.inputs) {
    const line = assignment.match(/(?:附件的可写区域（与文件共享字节）：|Writable area of the attachment \(with file shared bytes\): )([^\n]+)/);
    assert(line, 'no mapped log regions');
    assert.deepEqual(JSON.parse(line[1]),plan.inputs);
  }
  function calls(round) {
    return (plan.guest[round] ?? []).map(([name,args],i) => {
      const spec = body.tools.find(t => t.function.name === name)?.function;
      assert(spec, 'missing bound tool '+name);
      const keys = spec.parameters.required ?? [];
      assert.equal(keys.length,args.length);
      const values = screenProbe && name === 'shell_output' ? [screenActivity,0,true] : args;
      return {id:'file_'+message.slice(8)+'_'+round+'_'+i,type:'function',
        function:{name,arguments:JSON.stringify(Object.fromEntries(keys.map((key,i) => [key,values[i]])))}};
    });
  }
  const history = messages.slice(start + 1);
  const first = history.find(item => item.role === 'assistant' && item.tool_calls?.length)?.tool_calls[0];
  let round = 0, pending = [], awaiting;
  const completedReads = [];
  const terminals = new Map();
  const nativePages = [];
  const previews = [];
  if (first) {
    // A long earlier tool argument can fall out of the worker's context.
    // The id identifies the first retained turn of this exact assignment.
    // Every returned observation is still checked below. The session verifier
    // independently requires one HTTP response for every registered round.
    const coordinate = /^file_([0-9a-f]{32})_(0|[1-9][0-9]*)_0$/.exec(first.id);
    if (coordinate && coordinate[1] === message.slice(8)) {
      round = Number(coordinate[2]);
    } else {
      const id = waitId.exec(first.id);
      assert(id && id[1] === message.slice(8) && checkpoints,'invalid first scripted call');
      const saved = checkpoints.get(first.id);
      assert(saved && saved.script === plan.sha256 && saved.message === message,'unknown shell continuation');
      round = saved.round;
      pending = saved.pending;
    }
    assert(Number.isSafeInteger(round) && round < plan.guest.length, 'invalid scripted round');
  }
  for (const item of history) {
    if (item.role === 'assistant') {
      // Harness may store parallel tools as adjacent individual assistant calls.
      for (const call of item.tool_calls ?? []) {
        if (waitId.test(call.id)) {
          assert(!awaiting && pending.length === calls(round).length && pending.every(c => c.finished || c.read));
          const next = nextRead(pending,message,round,body.tools);
          assert(next && call.id === next.call.id && call.function.name === 'shell_output','unexpected shell continuation');
          assert.deepEqual(JSON.parse(call.function.arguments),JSON.parse(next.call.function.arguments));
          awaiting = next;
          continue;
        }
        const expected = calls(round)[pending.length];
        assert(expected && expected.id === call.id && expected.function.name === call.function.name, 'unexpected scripted call');
        assert.deepEqual(JSON.parse(call.function.arguments),JSON.parse(expected.function.arguments));
        pending.push({id:call.id, name:call.function.name, finished:false});
      }
    } else if (item.role === 'tool') {
      const control = awaiting && item.tool_call_id === awaiting.call.id ? awaiting : null;
      const call = control ? pending[control.index] : pending.find(c => c.id === item.tool_call_id);
      assert(call && !call.finished && (control || !call.read), 'unmatched tool result');
      const index = pending.indexOf(call);
      const coordinate = round+'/'+index;
      const rejected = item.content.startsWith('tool error:');
      const shell = call.name === 'shell_run' || call.name === 'native_run';
      let job, sourceJob, pageBytes;
      try {
        assert(!rejected, 'worker rejected '+call.name);
        if (control || shell || call.name === 'file_write') {
          sourceJob = JSON.parse(item.content);
          job = sourceJob;
          // A completed native process can still have unread output. Drain
          // the same activity, retaining the registered prefix for comparison.
          const native = plan.execution === 'native-tools' && call.name === 'native_run';
          const preview = native && plan.shell_previews?.[coordinate];
          if (control || (shell && plan.terminal_observations?.includes(coordinate) &&
              (job.state === 'running' || (preview && job.truncated)))) {
            call.read = shellPage(call.read,job,item.tool_call_id,native,preview);
            awaiting = null;
            if (job.state === 'running' || job.truncated) continue;
            const {prefix,...page} = call.read;
            completedReads.push({round,index,...page});
            pageBytes = Buffer.from(prefix,'base64');
            // Apply the ordinary first-page check after consuming the real final
            // page. All published bytes and intermediate states have separate receipts.
            job = {...job,offset:0,next_offset:pageBytes.length,truncated:pageBytes.length < job.total_bytes};
          }
        }
        const event = plan.execution === 'native-tools' && plan.recorded_sessions?.[coordinate];
        if (event) {
          assert.equal(call.name,'native_run');
          assert.match(job.activity,/^native-job_[0-9a-f]{32}$/);
          assert.equal(job.output,job.activity.replace(/^native-job_/, 'native-output_'));
          const previous = terminals.get(event.session);
          if (event.action === 'open') assert(!previous && job.offset === 0);
          if (previous) {
            assert.equal(job.activity,previous.activity);
            assert.equal(job.offset,previous.next_offset);
          }
          assert.equal(job.truncated,false,'terminal observation exceeds page');
          const page = shellPageBytes(job);
          assert.equal(page.length,job.next_offset-job.offset);
          assert(Number.isSafeInteger(job.version) && job.version >= 0);
          if (previous) {
            assert(job.version >= previous.version);
            if (job.version === previous.version) {
              assert.equal(job.total_bytes,previous.total_bytes);
              assert.equal(job.state,previous.state);
            }
          }
          // Timing can move bytes between observations. Keep exact per-call
          // differences visible, alongside the original state and exit tests.
          const sha = createHash('sha256').update(page).digest('hex');
          nativePages.push({round,index,session:event.session,action:event.action,
            version:job.version,offset:job.offset,state:job.state,exit_code:job.exit_code,
            bytes:page.length,sha256:sha,original_bytes:event.original_bytes,
            original_sha256:event.original_sha256,identical:event.original_sha256 == null ? null :
              event.original_bytes === page.length && event.original_sha256 === sha});
          assert.equal(job.next_offset,job.total_bytes);
          if (event.expected === 'running') {
            assert(job.state === 'running' || (event.readonly_tail && job.state === 'completed'),
              'early exit before a live terminal operation');
          } else {
            assert.equal(job.state,event.action === 'interrupt' ? 'cancelled' : 'completed');
            if (event.expected != null) assert.equal(job.exit_code,Number(event.expected));
          }
          terminals.set(event.session, job);
        } else if (screenProbe && shell) {
          assert(['completed','running'].includes(job.state) && typeof job.activity === 'string');
          screenActivity = job.activity;
        } else if (shell || call.name === 'file_write') {
          assert.equal(job.state,'completed',call.name+' did not complete');
          const expected = plan.shell_previews?.[coordinate];
          const exitCode = plan.shell_exit_codes?.[coordinate] ?? expected?.exit_code ?? 0;
          assert.equal(job.exit_code,exitCode,call.name+' exit '+job.exit_code);
          if (plan.execution === 'native-tools') {
            const image = plan.image_observations?.[coordinate];
            const denial = plan.pre_spawn_rejections?.[coordinate];
            if (image) {
              const observed = JSON.parse(job.text);
              assert.equal(observed.format, image.format);
              assert.equal(observed.sha256, image.sha256, 'viewed image differs from recording');
              assert([observed.width, observed.height].every(n => Number.isSafeInteger(n) && n > 0));
            }
            if (denial) {
              assert(job.text.startsWith('Q594 '));
              const record = JSON.parse(job.text.slice(5));
              assert.equal(record.state, 'rejected_before_spawn');
              assert.equal(record.rejection_sha256, denial);
              assert.equal(record.ordinal, round);
            }
          }
          if (expected && shell) {
            if (expected.clock) {
              assert(task === 'organization-json-generator' && round === 6 && index === 0
                && expected.clock.field === 'metadata.timestamp'
                && plan.sha256 === '8267ddc98f317493c35196140e1d24d6497d085f6ffee380f6f545e9d4280f88'
                && plan.round_sha256[round] === organizationPreviewRound, 'unregistered clock preview');
            }
            if (expected.listing) assertListingRegistration(task,plan,round,index,expected);
            else assert.equal(job.total_bytes,expected.total_bytes,'recorded shell output size');
            assert.equal(job.offset,0,'first shell output offset');
            assert.equal(job.next_offset,expected.preview_bytes,'shell preview boundary');
            assert.equal(job.truncated,job.next_offset < job.total_bytes,'shell preview continuation');
            const bytes = pageBytes ?? shellPageBytes(job);
            assert.equal(bytes.length,expected.preview_bytes,'shell preview length');
            previews.push({round,index,total_bytes:job.total_bytes,preview_bytes:bytes.length,
              ...(expected.listing ? listingReceipt(bytes,job.total_bytes,expected) : previewReceipt(bytes,expected,now))});
          } else {
            assert.equal(job.truncated,false);
          }
        }
      } catch (error) {
        const terminal = ['cancelled', 'timed_out', 'failed', 'interrupted'].includes(sourceJob?.state) ||
          (sourceJob?.state === 'completed' && Number.isInteger(sourceJob.exit_code));
        const sameActivity = !control || (sourceJob?.activity === control.control.activity &&
          sourceJob?.output === control.control.output && sourceJob?.offset === control.control.next_offset);
        // A direct shell invocation that returned a tool error has no job ID.
        // Its matched call ID and arguments identify the rejected operation.
        const shellRejected = !control && rejected && shell;
        if (diagnose && error.code === 'ERR_ASSERTION' && (shellRejected || (terminal && sameActivity))) {
          const bytes = Buffer.from(item.content);
          error.fixedDivergence = {lane, task, message, input, round, operation:index,
            script_sha256:plan.sha256, logical_sha256:plan.round_sha256[round],
            tool:call.name, original_call:call.id, source_call:item.tool_call_id,
            state:shellRejected ? 'tool_error' : sourceJob.state, exit_code:sourceJob?.exit_code ?? null, result_bytes:bytes.length,
            result_sha256:createHash('sha256').update(bytes).digest('hex'), result:item.content};
        }
        throw error;
      }
      call.finished = true;
      if (pending.length === calls(round).length && pending.every(c => c.finished)) {
        round++;
        pending = [];
      }
    }
  }
  assert(!awaiting,'missing shell_output result');
  const next = nextRead(pending,message,round,body.tools);
  if (next) {
    assert(pending.length === calls(round).length && pending.every(c => c.finished || c.read),'missing original tool result');
    checkpoints?.set(next.call.id,{script:plan.sha256,message,round,pending:structuredClone(pending)});
  } else assert.equal(pending.length,0);
  const replayEnd = plan.final_tool_reply === true && round === plan.rounds.length && !next;
  assert(round < plan.rounds.length || replayEnd);
  const control = replayEnd ? {kind:'replay_end',after_round:round-1} : next?.control;
  const toolCalls = next ? [next.call] : calls(round);
  if (!toolCalls.length && (replayEnd || round === plan.rounds.length - 1)) {
    const last = history.at(-1);
    const reason = deliveryFeedback(last);
    if (reason) {
      const error = new Error('fixed final reply rejected by guest: ' + reason);
      const finalRound = replayEnd ? round - 1 : round;
      error.fixedDivergence = {lane, task, message, input, round:finalRound, state:'missing_delivery',
        delivery_reason:reason, script_sha256:plan.sha256, logical_sha256:plan.round_sha256[finalRound],
        result_bytes:Buffer.byteLength(last.content),
        result_sha256:createHash('sha256').update(last.content).digest('hex'), result:last.content};
      throw error;
    }
  }
  if (replayEnd) {
    const receipt = 'replay_end:'+plan.sha256+':'+message;
    assert(!checkpoints?.has(receipt) && !history.some(m => m.role === 'assistant' && m.content === 'complete' &&
      !m.tool_calls?.length), 'request after the replay-end control');
    checkpoints?.set(receipt,true);
  }
  const logicalBytes = replayEnd ? Buffer.byteLength('complete') :
    next ? Buffer.byteLength(next.call.function.arguments) : plan.logical_bytes[round];
  const tokens = Math.max(1,Math.ceil(logicalBytes/4));
  const delta = toolCalls.length ? {tool_calls:toolCalls.map((c,i) => ({index:i,...c}))} : {content:'complete'};
  const head = {object:'chat.completion.chunk',created:0,model};
  const chunk = (delta,finish_reason) => ({...head,choices:[{index:0,delta,finish_reason}]});
  const records = [chunk({role:'assistant'},null),chunk(delta,null),chunk({},toolCalls.length?'tool_calls':'stop'),
    {...head,choices:[],usage:{prompt_tokens:12,completion_tokens:tokens,total_tokens:12+tokens,
      ...(control ? {} : {logical_output_bytes:logicalBytes,token_count_rule:"logical-utf8-ceil4-v1"})}}];
  function parts() {
    const prefix = 'data: {"id":"chatcmpl-';
    return [prefix,...records.map((r,i) => '",'+JSON.stringify(r).slice(1)+'\n\n'+
      (i+1===records.length?'data: [DONE]\n\n':prefix))];
  }
  return {source,body,parts,observation:{role:'worker',message,input,index:Number(index),task,...(replayEnd ? {} : {sequence:round}),
    worker_plan:plan.version,tool:toolCalls[0]?.function.name ?? null, tools:toolCalls.map(c => c.function.name),
    script_sha256:plan.sha256,...(control ? {shell_control:control} : {
      logical_sha256:plan.round_sha256[round],logical_bytes:logicalBytes,output_tokens:tokens,recorded_ns:plan.recorded_ns?.[round]}),
    ...(completedReads.length ? {shell_terminals:completedReads} : {}),
    ...(nativePages.length ? {native_terminal_pages:nativePages} : {}),
    ...(previews.length ? {shell_previews:previews} : {}),
    begin_ns:begin}};
}
