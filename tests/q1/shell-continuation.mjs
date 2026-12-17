import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {readFileSync, writeFileSync, renameSync} from 'node:fs';
import {join} from 'node:path';

export const waitId = /^wait_([0-9a-f]{32})_(\d+)_(\d+)_(\d+)$/;
const hash = bytes => createHash('sha256').update(bytes).digest('hex');

// A worker can trim the opening tool call, and its next TCP connection can be
// accepted by a different shard. Only the live run's private scratch is shared.
export function waitCheckpoints(directory) {
  return {
    get(id) {
      assert(waitId.test(id));
      return JSON.parse(readFileSync(join(directory,id),'utf8'));
    },
    set(id, value) {
      assert(waitId.test(id));
      const temp = join(directory,id+'.'+process.pid+'.tmp');
      writeFileSync(temp,JSON.stringify(value),{mode:0o600});
      renameSync(temp,join(directory,id));
    }
  };
}

export function shellPageBytes(job) {
  assert.equal(typeof job.text,'string');
  if (job.bytes === undefined) return Buffer.from(job.text,'utf8');
  assert(Array.isArray(job.bytes) && job.bytes.every(n => Number.isInteger(n) && n >= 0 && n <= 255));
  const bytes = Buffer.from(job.bytes);
  assert.equal(bytes.toString('utf8'),job.text,'shell display differs from raw bytes');
  return bytes;
}

export function shellPage(previous, job, source, native = false, preview) {
  if (native) {
    assert.match(job.activity,/^native-job_[0-9a-f]{32}$/);
    assert.equal(job.output,job.activity.replace(/^native-job_/, 'native-output_'));
    if (job.state === 'running') {
      assert.equal(job.version === 0, job.total_bytes === 0);
    } else {
      assert(job.version > 0);
      if (previous?.state === 'running') assert(job.version > previous.version);
    }
  } else {
    assert.match(job.activity,/^activity_[0-9a-f]{32}$/);
    assert.match(job.output,/^environment-region_[0-9a-f]{32}$/);
  }
  assert.equal(job.stream,'stdout+stderr');
  for (const key of ['offset','next_offset','total_bytes','version'])
    assert(Number.isSafeInteger(job[key]) && job[key] >= 0,'invalid shell page '+key);
  assert.equal(job.offset,previous?.next_offset ?? 0,'noncontiguous shell page');
  assert(job.offset <= job.next_offset && job.next_offset <= job.total_bytes,'invalid shell page bounds');
  assert.equal(job.truncated,job.next_offset < job.total_bytes);
  if (previous) {
    assert.equal(job.activity,previous.activity,'different shell activity');
    assert.equal(job.output,previous.output,'different shell output object');
    assert(job.version >= previous.version && job.total_bytes >= previous.total_bytes,'shell output moved backward');
    if (job.version === previous.version) assert.equal(job.total_bytes,previous.total_bytes);
    if (previous.state === 'completed') {
      assert.equal(job.state,'completed');
      assert.equal(job.exit_code,previous.exit_code);
      assert.equal(job.total_bytes,previous.total_bytes);
    }
  } else if (native && preview && job.state === 'completed') {
    assert(job.truncated && job.next_offset === preview.preview_bytes,'invalid native preview boundary');
  } else assert.equal(job.state,'running');
  assert(['completed','running'].includes(job.state),'shell job ended in state '+job.state);
  if (job.state === 'running') assert.equal(job.exit_code,null);
  else assert(Number.isSafeInteger(job.exit_code),'completed shell has no exit code');
  const bytes = shellPageBytes(job);
  assert.equal(bytes.length,job.next_offset-job.offset,'shell bytes do not cover their offsets');
  assert(bytes.length <= (previous ? 32768 : 4096));
  if (job.truncated) assert(bytes.length > 0,'empty truncated shell page');
  const prefix = Buffer.from(previous?.prefix ?? '', 'base64');
  const page = {source,activity:job.activity,output:job.output,version:job.version,
    state:job.state,exit_code:job.exit_code,offset:job.offset,next_offset:job.next_offset,
    total_bytes:job.total_bytes,page_sha256:hash(bytes),number:(previous?.number ?? -1)+1};
  return {...page,prefix:Buffer.concat([prefix,bytes.subarray(0,4096-prefix.length)]).toString('base64')};
}

export function nextRead(pending, message, round, tools) {
  const index = pending.findIndex(c => c.read && !c.finished);
  if (index < 0) return null;
  const {prefix,...page} = pending[index].read;
  const id = 'wait_'+message.slice(8)+'_'+round+'_'+index+'_'+page.number;
  const spec = tools.find(t => t.function.name === 'shell_output')?.function;
  assert(spec && spec.parameters.required.length === 3,'shell_output is not bound');
  const [activity,offset,wait] = spec.parameters.required;
  const args = {[activity]:page.activity,[offset]:page.next_offset,[wait]:page.state === 'running'};
  return {index,call:{id,type:'function',function:{name:'shell_output',arguments:JSON.stringify(args)}},
    control:{kind:'shell_output',round,index,id,wait:args[wait],...page}};
}
