import {createHash} from 'node:crypto';
import {createServer} from 'node:http';
import {appendFileSync, mkdirSync, writeFileSync} from 'node:fs';
import {dirname, join, resolve} from 'node:path';
import {pathToFileURL} from 'node:url';
import {parseArgs} from 'node:util';
import {createInterface} from 'node:readline';
import {decide} from './gateway-model.mjs';

export function logicalUsage(body) {
  const bytes = Buffer.byteLength(body, 'utf8');
  const tokens = Math.max(1, Math.ceil(bytes / 4));
  return {prompt_tokens: 12, completion_tokens: tokens, total_tokens: 12 + tokens,
    logical_output_bytes: bytes, token_count_rule: 'logical-utf8-ceil4-v1'};
}

function completion(body, begin, history) {
  if (body.stream !== true) throw new Error('streaming request required');
  const {text, call, calls = call ? [call] : [], logicalCalls, ...identity} = decide(body, history);
  const usage = logicalUsage(logicalCalls ? JSON.stringify(logicalCalls) : text);
  const observation = {...identity, logical_output_bytes: usage.logical_output_bytes, output_tokens: usage.completion_tokens, tool: calls[0]?.name ?? null, begin_ns: begin};
  if (calls.length > 1) observation.tools = calls.map(c => c.name);
  return {observation, parts: () => frameParts(body, text, calls, usage)};
}

// Keep the request-derived ID field separate until the encoder has its hash.
function frameParts(body, text, calls, usage) {
  const base = {object: 'chat.completion.chunk', created: 0, model: body.model};
  const record = (delta, finish_reason = null) => ({...base, choices: [{index: 0, delta, finish_reason}], usage: null});
  const delta = calls.length ? {tool_calls: calls.map((call, index) => ({index, id: call.id, type: 'function',
    function: {name: call.name, arguments: JSON.stringify(call.arguments)}}))} : {content: text};
  const records = [record({role: 'assistant'}), record(delta), record({}, calls.length ? 'tool_calls' : 'stop')];
  if (body.stream_options?.include_usage) records.push({...base, choices: [], usage});
  const prefix = 'data: {"id":"chatcmpl-';
  const parts = [prefix];
  for (const [i, chunk] of records.entries()) {
    const suffix = i + 1 === records.length ? 'data: [DONE]\n\n' : prefix;
    parts.push('",' + JSON.stringify(chunk).slice(1) + '\n\n' + suffix);
  }
  return parts;
}

function responseId(wire) {
  return createHash('sha256').update(wire).digest('hex').slice(0, 24);
}

const toolsField = Buffer.from(',"tools":');
let schema;

// The guest repeats its whole tool schema on every turn. Reuse only an exact
// wire match. Parsing both sides as complete objects proves that this is a
// top-level field; a nested field, another layout, or a new schema uses JSON.parse.
function decodeRequest(wire, history) {
  const p = history?.layout;
  if (history) history.appended = null;
  if (p && wire.length > p.before.length + p.after.length + 1 && wire[p.before.length] === 44
      && wire.subarray(0, p.before.length).equals(p.before)
      && wire.subarray(-p.after.length).equals(p.after)) {
    const end = wire.length - p.after.length;
    const text = '[' + wire.toString('utf8', p.before.length + 1, end) + ']';
    try {
      const added = JSON.parse(text);
      if (added.length) {
        const source = {...p.source, messages:p.source.messages.concat(added)};
        history.appended = {source, added, text, end};
        return source;
      }
    } catch (err) {
      if (!(err instanceof SyntaxError)) throw err;
    }
  }
  const start = wire.indexOf(toolsField);
  if (schema && start >= 0) {
    const end = start + schema.wire.length;
    if (wire[end] === 44 && wire.subarray(start, end).equals(schema.wire)) {
      try {
        const prefix = JSON.parse(wire.toString('utf8', 0, start) + '}');
        const suffix = JSON.parse('{' + wire.toString('utf8', end + 1));
        if (Object.keys(suffix).length) return {...prefix, tools: schema.tools, ...suffix};
      } catch (error) {
        if (!(error instanceof SyntaxError)) throw error;
      }
    }
  }
  const body = JSON.parse(wire);
  if (start >= 0 && Array.isArray(body?.tools) && wire.length <= 1024 * 1024) {
    const field = Buffer.from(',"tools":' + JSON.stringify(body.tools));
    if (wire.subarray(start, start + field.length).equals(field)) schema = {wire: field, tools: body.tools};
  }
  return body;
}

export function fixedDecision(wire, model, begin, history) {
  const source = decodeRequest(wire, wire.length <= 256 * 1024 ? history : null);
  if (!source || typeof source !== 'object' || Array.isArray(source)) throw new Error('expected a model request');
  if ('stream_options' in source && (!source.stream_options || typeof source.stream_options !== 'object'
      || Array.isArray(source.stream_options))) throw new Error('invalid stream_options');
  const body = {...source, model, temperature: 0};
  delete body.top_p;
  delete body.top_k;
  body.stream_options = {...source.stream_options, include_usage: true};
  return {...completion(body, begin, wire.length <= 256 * 1024 ? history : null), source, body};
}

export function server({trace, samples} = {}) {
  const seen = new Set();
  if (samples) mkdirSync(samples, {recursive: true});
  function sample(key, body) {
    if (samples && !seen.has(key)) {
      writeFileSync(join(samples, key + '.json'), JSON.stringify(body), {mode: 0o600});
      seen.add(key);
    }
  }
  return createServer({noDelay: true}, async (req, res) => {
    if (req.method !== 'POST' || req.url !== '/v1/chat/completions') {
      res.writeHead(404).end();
      return;
    }
    const begin = Number(process.hrtime.bigint());
    let body, observation;
    try {
      const parts = [];
      for await (const data of req) parts.push(data);
      const wire = Buffer.concat(parts);
      body = JSON.parse(wire);
      const reply = completion(body, begin);
      observation = reply.observation;
      sample(observation.role + (observation.tool && observation.sequence > 1 ? '-with-result' : ''), body);
      res.writeHead(200, {'content-type': 'text/event-stream', 'cache-control': 'no-cache'});
      res.end(reply.parts().join(responseId(wire)));
    } catch (err) {
      observation = {error: err.message, begin_ns: begin};
      if (body) sample('error', body);
      res.writeHead(409, {'content-type': 'application/json'}).end(JSON.stringify({error: {message: err.message}}));
    } finally {
      if (trace) appendFileSync(trace, JSON.stringify({...observation, end_ns: Number(process.hrtime.bigint())}) + '\n');
    }
  });
}

if (process.argv[1] && pathToFileURL(resolve(process.argv[1])).href === import.meta.url) {
  const {values} = parseArgs({options: {stdio: {type: 'boolean'}, config: {type: 'string'}, port: {type: 'string', default: '0'},
    trace: {type: 'string'}, samples: {type: 'string'}}});
  if (values.stdio) {
    // One normalized JSON request per line. The trace records the actual decision interval.
    const lines = createInterface({input: process.stdin, crlfDelay: Infinity});
    process.stdout.write('ready\n');
    for await (const wire of lines) {
      const begin = Number(process.hrtime.bigint());
      let observation, result;
      try {
        const reply = completion(JSON.parse(wire), begin);
        observation = reply.observation;
        result = {sse: reply.parts().join(responseId(wire))};
      } catch (error) {
        observation = {error: error.message, begin_ns: begin};
        result = {error: error.message};
      }
      if (values.trace) appendFileSync(values.trace, JSON.stringify({...observation, end_ns: Number(process.hrtime.bigint())}) + '\n');
      process.stdout.write(JSON.stringify(result) + '\n');
    }
  } else {
    if (!values.config) throw new Error('supply --config PATH for the guest boot configuration');
    const http = server(values);
    http.listen(Number(values.port), '127.0.0.1', () => {
      const port = http.address().port;
      mkdirSync(dirname(values.config), {recursive: true});
      writeFileSync(values.config, 'MODEL_BASE_URL=http://10.0.2.2:' + port + '/v1\nMODEL_NAME=terminal-fixed\n', {mode: 0o600});
      console.log('terminal-fixed listening on 127.0.0.1:' + port);
    });
  }
}
