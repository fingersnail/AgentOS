import { access, mkdtemp, readFile, rename, rm, writeFile } from 'node:fs/promises';
import { createHash } from 'node:crypto';
import { constants as bufferLimits } from 'node:buffer';
import { appendFileSync, watch } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, resolve } from 'node:path';
import { pathToFileURL, fileURLToPath } from 'node:url';
import { GatewaySocketClosed, runScenario } from '../qemu.mjs';

import { RowArchive } from './row-archive.mjs';
import { vcpuWindow } from './vcpu-window.mjs';
import { divergenceSocket, fixedDivergence } from './fixed-divergence.mjs';
import { attachmentChunks, attachmentWindow, inlineEnvelope, stagingLimit } from '../../components/webgw/assets/attachments.mjs';

const root = fileURLToPath(new URL('../../', import.meta.url));
const fields = ['segments', 'code_missing', 'environment_missing', 'rebinds', 'shell_calls', 'file_calls'];

// Dynamic bound tool names may contain filenames. Stable built-ins keep their
// names, and other tools receive equality labels within this receipt.
const namedTools = new Set(('native_run shell_run shell_output shell_cancel file_list file_read file_search file_write file_edit file_bind ' +
  'linux.mount_tools work.buffer work.compute work.declare_delivery work.run_file work.save clock.now ' +
  'display.publish stream.submit stream.start stream.frame.read env.bind env.list').split(' '));

function labels() {
  const ids = new Map();
  return value => {
    if (!ids.has(value)) ids.set(value, ids.size + 1);
    return ids.get(value);
  };
}

function auditEvent(r, ordinal) {
  if (r.kind === 'model') return {kind: 'request'};
  if (r.kind !== 'tool-call' && r.kind !== 'tool') return null;
  const event = {kind: r.kind, tool_id: ordinal(r.tool)};
  if (namedTools.has(r.tool)) event.tool = r.tool;
  if (r.kind === 'tool-call' && Object.hasOwn(r, 'arguments')) {
    // The quality kernel emits only value kinds and byte lengths.
    event.arguments = r.arguments;
  }
  if (r.kind === 'tool') {
    event.success = r.success;
    for (const key of ['state', 'exit_code', 'error_class', 'truncated']) {
      if (Object.hasOwn(r, key)) event[key] = r[key];
    }
    if (r.success === false && r.detail) event.error_prefix_id = ordinal(r.detail);
  }
  return event;
}

// Preserve observed ordering separately for each concurrently running input.
export function toolAudit(records, message, complete) {
  const ordinal = labels(), sequences = new Map();
  const tickets = new Map(), children = new Map(), jobs = [];
  let valid = complete;
  for (const r of records) {
    // A worker can finish after its polling response. Join by the OS
    // ticket, independent of other lanes and the serial flush order.
    if (r.kind === 'native-dispatch') {
      if (r.child_pid !== undefined) {
        if (!children.has(r.activity)) children.set(r.activity, new Map());
        const group = children.get(r.activity);
        group.set(r.child_pid, group.has(r.child_pid) ? null : r);
        continue;
      }
      if (!tickets.has(r.activity)) tickets.set(r.activity, new Map());
      const entries = tickets.get(r.activity);
      const number = r.control_number ?? 0;
      entries.set(number, entries.has(number) ? null : r);
      continue;
    }
    if (!message || r.message !== message || !r.input) continue;
    if (r.kind === 'tool' && r.tool === 'native_run') jobs.push(r);
    const event = auditEvent(r, ordinal);
    if (!event) continue;
    if (!sequences.has(r.input)) sequences.set(r.input, []);
    sequences.get(r.input).push(event);
  }
  const audit = {serial_complete: complete, inputs: [...sequences.values()]};
  if (tickets.size && jobs.length) {
    const traces = [], seen = new Map(), groups = [];
    for (const reply of jobs) {
      const ticket = reply.native_activity;
      const number = seen.get(ticket) ?? 0;
      seen.set(ticket, number + 1);
      const r = tickets.get(ticket)?.get(number);
      if (!r || !reply.native_coordinate || !reply.success) {
        valid = false;
        continue;
      }
      if (!r.complete) valid = false;
      if (!number && (r.child_pids || children.has(ticket))) {
        // Concurrent lives cannot be flattened into one call stack. Retain
        // the independent trees and keep the linear-only check conservative.
        valid = false;
        const group = children.get(ticket) ?? new Map();
        const pids = r.child_pids ?? [];
        const observed = pids.map(pid => group.get(pid));
        const complete = r.complete && group.size === pids.length &&
          new Set(pids).size === pids.length && observed.every(c => c?.complete);
        groups.push({activity:ticket, coordinate:reply.native_coordinate,
          complete, pids, children:observed.filter(Boolean).map(c =>
            ({pid:c.child_pid, events:c.events, complete:c.complete,
              ...(c.detached ? {detached:true} : {})}))});
      }
      traces.push({coordinate:reply.native_coordinate, activity:r.activity,
        ...(number ? {control_number:number, control_pending:r.control_pending,
          process_state:reply.state, process_exit:reply.exit_code} : {}),
        ...(r.directory_times === undefined ? {} : {directory_times:r.directory_times}),
        command_sha256:r.command_sha256, events:r.events});
    }
    for (const [ticket, n] of seen) {
      if (tickets.get(ticket)?.size !== n) valid = false;
    }
    audit.native_dispatch = {complete:valid, jobs:traces};
    if (groups.length) audit.native_children = groups;
  }
  return audit;
}

export function mechanisms(records, message, count, complete) {
  const result = Object.fromEntries(fields.map(k => [k, null]));
  const handoffs = records.filter(r => r.kind === 'handoff' && r.message === message);
  const inputs = new Set(handoffs.map(r => r.input));
  const summaries = new Map(records.filter(r => r.kind === 'task-mechanisms'
    && (inputs.has(r.input) || (message && r.message === message))).map(r => [r.input, r]));
  if (summaries.size && [...inputs].every(id => summaries.has(id))) {
    for (const k of fields) {
      const values = [...summaries.values()].map(r => r[k]);
      if (values.every(n => Number.isSafeInteger(n) && n >= 0)) result[k] = values.reduce((sum, n) => sum + n, 0);
    }
  }
  if (count === 1 && complete && inputs.size) {
    const calls = records.filter(r => r.kind === 'tool');
    // A named file interface may run several times without compiling another segment.
    // Only the kernel's per-input summary counts submissions on that path.
    if (!calls.some(r => r.tool === 'work.run_file'))
      result.segments ??= calls.filter(r => r.success && ['stream.submit', 'work.compute'].includes(r.tool)).length;
    result.shell_calls ??= calls.filter(r => r.tool.startsWith('shell_')).length;
    result.file_calls ??= calls.filter(r => r.tool.startsWith('file_')).length;
  }
  const requests = new Map(records.filter(r => r.kind === 'model' && r.message === message)
    .map(r => [r.request, r.role]));
  if (requests.size) {
    result.calls_by_role = {};
    for (const role of requests.values()) result.calls_by_role[role] = (result.calls_by_role[role] ?? 0) + 1;
    result.completed_computations = records.filter(r => r.kind === 'tool' && inputs.has(r.input)
      && ['work.compute','work.run_file'].includes(r.tool) && r.success).length;
    if (handoffs.some(r => typeof r.compute_delivery === 'boolean')) {
      result.delivery_modes = handoffs.map(({input, environment, compute_delivery}) => ({input, environment, compute_delivery}));
      result.computed_files = records.filter(r => r.kind === 'computed-file' && inputs.has(r.input))
        .map(({input, name, path, bytes, flow}) => ({input, name, path, bytes, flow}));
    }
  }
  return {input: handoffs[0]?.input ?? null, ...result};
}

// The failure belongs to the old input. Only a later handoff of the same
// original message establishes a replacement. Never export free-form errors.
export function reassignmentCauses(records, serial = []) {
  const labels = new Map([
    ['OutputLimit', 'output_limit'], ['ContentFiltered', 'content_filtered'],
    ['InvalidResponse', 'invalid_response'], ['incomplete model reply', 'invalid_response'],
    ['model round limit', 'round_limit'], ['consecutive tool failure limit', 'consecutive_tool_failures'],
    ['Transport', 'transport'], ['Cancelled', 'model_cancelled'], ['QueueFull', 'queue_full'],
    ['Activity has been canceled', 'activity_cancelled'], ['Assigned agent was deleted', 'agent_deleted'],
  ]);
  const current = new Map(), replacements = [];
  for (const [index, record] of records.entries()) {
    let {kind, message, input, reason} = record;
    if (kind === 'inspection-message' && Array.isArray(record.gap?.Reassign)) {
      const [id, failure] = record.gap.Reassign;
      if (id?.kind !== 'web-input') continue;
      // Inspection logs serialize ObjectId.random as a Rust u128. Recover its
      // original JSON token before comparing it with a handoff's hex ID.
      let random = id.random;
      if (!Number.isSafeInteger(random)) {
        if (!serial[index]) continue;
        const exact = JSON.parse(serial[index].slice(8), (key, value, ctx) => key === 'random' ? ctx?.source : value);
        random = exact.gap.Reassign[0].random;
        if (typeof random !== 'string' || !/^\d{1,39}$/.test(random)) continue;
      }
      message = record.subject;
      input = 'web-input_' + BigInt(random).toString(16).padStart(32, '0');
      kind = 'failure';
      reason = failure;
    }
    if (!message || !input) continue;
    const previous = current.get(message);
    if (kind === 'handoff' && previous?.input !== input) {
      if (previous) replacements.push({message, previous_input: previous.input, input,
        cause: previous.cause ?? 'unknown'});
      current.set(message, {input});
    } else if (kind === 'failure' && previous?.input === input) {
      const cause = labels.get(reason) ?? 'unknown';
      previous.cause = previous.cause === undefined || previous.cause === cause ? cause : 'unknown';
    }
  }
  return replacements;
}

export async function writeHandoffCauses(spec, trace, serial) {
  if (process.env.Q1_REQUEST_SHAPES !== '1' || !spec.env.Q1_FIXED_DIVERGENCES) return;
  try {
    const path = resolve(dirname(spec.public_outputs), 'handoff-causes.json');
    await writeFile(path, JSON.stringify(reassignmentCauses(trace, serial)), {flag: 'wx'});
  } catch (error) {
    console.error('Could not write handoff diagnostics:', error.message);
  }
}

export async function waitGatewayReady(socket) {
  for (;;) {
    const event = JSON.parse(await socket.receive());
    if (event.type === 'ready') return;
    if (event.type === 'error') throw new Error('gateway rejected the browser command');
  }
}

export async function gateway(socket, tasks, saveProgress, sample, diagnostics, reconnect) {
  for (let attempt = 0; ; attempt++) {
    try { await waitGatewayReady(socket); break; }
    catch (error) {
      if (!reconnect || !(error instanceof GatewaySocketClosed) || attempt >= 3) throw error;
      socket.close();
      socket = await reconnect();
    }
  }
  if (diagnostics || reconnect) {
    const observe = () => diagnostics ? divergenceSocket(socket, diagnostics.path, diagnostics.script) : socket;
    let input = observe();
    const reopen = reconnect && (async () => {
      if (diagnostics) input.close();
      socket.close();
      socket = await reconnect();
      input = observe();
      return input;
    });
    try { return await gatewayBatch(input, tasks, 0, saveProgress, sample, reopen); }
    finally {
      if (diagnostics) input.close();
      socket.close();
    }
  }
  const stops = tasks.length === 1 && tasks[0].model_stops;
  if (!stops) return gatewayBatch(socket, tasks, 0, saveProgress, sample);

  // The recorder can report a delivery retry even when the worker cannot
  // publish a final reply. Successful exports start at the public projection.
  const file = 'retry-after-stop.json';
  let watcher, pending;
  let retry = new Promise((resolveEvent, reject) => {
    async function check() {
      try {
        const stop = JSON.parse(await readFile(resolve(stops, file), 'utf8'));
        resolveEvent({stop: true, raw: JSON.stringify({...stop, type: 'quality-stop'})});
      } catch (error) {
        if (error.code !== 'ENOENT') reject(error);
      }
    }
    watcher = watch(stops, (_event, name) => { if (name === file) void check(); });
    watcher.on('error', reject);
    void check();
  });
  const input = {
    send: raw => socket.send(raw),
    async receive() {
      pending ??= Promise.resolve(socket.receive()).then(raw => ({raw}));
      const event = await Promise.race(retry ? [pending, retry] : [pending]);
      if (event.stop) retry = null;
      else pending = null;
      return event.raw;
    }
  };
  try {
    return await gatewayBatch(input, tasks, 0, saveProgress, sample);
  } finally {
    watcher?.close();
  }
}

// Read the version pinned by the final handoff through the same commands as the browser.
function* exportFile(message, path, members) {
  const paths = yield {type: 'files', message};
  const names = members ?? [path];
  if (!Array.isArray(paths) || paths.some(p => p.kind !== 'text') ||
      new Set(paths.map(p => p.value)).size !== paths.length ||
      names.some(name => !paths.some(p => p.value === name)))
    throw new Error('gateway file manifest differs from the declared output');
  return yield* readExport(message, path);
}

function* readExport(message, path, metadata) {
  const chunks = [];
  let offset = 0, size, input;
  do {
    const values = yield {type: 'export', message, path, offset, ...(metadata && {metadata: true})};
    const [length, bytes, assignment, header] = values;
    if (metadata) {
      const current = header?.kind === 'text' && JSON.parse(header.value);
      if (!current || ['path','input','kind','mode','length'].some(k => current[k] !== metadata[k]) ||
          assignment?.value !== metadata.input || Number(length?.value) !== metadata.length)
        throw new Error('gateway workspace revision changed during export');
    }
    const total = Number(length?.value);
    if (values.length !== (metadata ? 4 : 3) || length?.kind !== 'u64' || !Number.isSafeInteger(total) ||
        total < offset || total > bufferLimits.MAX_LENGTH || bytes?.kind !== 'bytes' || !Array.isArray(bytes.value) ||
        bytes.value.length > total - offset || (!bytes.value.length && offset < total) ||
        !bytes.value.every(n => Number.isInteger(n) && n >= 0 && n <= 255) ||
        assignment?.kind !== 'object' || !/^web-input_[0-9a-f]{32}$/.test(assignment.value) ||
        (input !== undefined && (input !== assignment.value || size !== total)))
      throw new Error('inconsistent gateway file export');
    size = total;
    input = assignment.value;
    chunks.push(Buffer.from(bytes.value));
    offset += bytes.value.length;
  } while (offset < size);
  const data = Buffer.concat(chunks, size);
  return {path, input, bytes: size, sha256: createHash('sha256').update(data).digest('hex'),
    base64: data.toString('base64')};
}

export function* exportWorkspace(message, label, declared, roots, live = false) {
  const values = yield {type: 'files', message, metadata: true};
  const entries = [];
  const found = new Set();
  let input;
  const headers = values.map(v => {
    if (v.kind !== 'text') throw new Error('invalid workspace metadata');
    return JSON.parse(v.value);
  }).filter(h => roots.some(root => h.path === root || h.path.startsWith(root + '/')))
    .sort((a,b) => Buffer.compare(Buffer.from(a.path), Buffer.from(b.path)));
  // A live worker may declare different files or directories during its turn.
  // The gateway has already pinned that handoff. Older kernels identify its
  // files individually and supply no marker for explicitly declared directories.
  const published = live && headers.filter(h => h.kind === 'file' ||
    (h.kind === 'directory' && (h.declared ?? declared.includes(h.path)))).map(h => h.path);
  if (live && !published.length) throw new Error('the worker published no workspace outputs');
  for (const h of headers) {
    // Linux capture visits every directory and reads only selected files.
    if (!live && h.kind === 'file' && !declared.some(p => h.path === p || h.path.startsWith(p + '/'))) continue;
    if (found.has(h.path) || !Number.isInteger(h.mode) || h.mode < 0 || h.mode > 0o777 ||
        !Number.isSafeInteger(h.length) || h.length < 0 || !/^web-input_[0-9a-f]{32}$/.test(h.input) ||
        (input !== undefined && input !== h.input)) throw new Error('invalid workspace entry');
    input = h.input;
    found.add(h.path);
    const entry = {path: '/' + h.path, kind: h.kind, mode: h.mode, length: h.length};
    if (h.kind === 'file') {
      entry.base64 = (yield* readExport(message, h.path, h)).base64;
    } else if (h.kind !== 'directory' || h.length !== 0) {
      throw new Error('unexpected workspace output: ' + h.path);
    }
    entries.push(entry);
  }
  if (!live && declared.some(p => !found.has(p))) throw new Error('missing declared workspace output');
  const data = Buffer.from(JSON.stringify({format: 'workspace-v2', entries,
    ...(live && {published_paths: published.map(p => '/' + p)})}));
  return {path: label, format: 'workspace-v2', input, bytes: data.length,
    sha256: createHash('sha256').update(data).digest('hex'), base64: data.toString('base64')};
}

function* exportDelivery(message, label, members, metadata, roots = ['app', 'data'], live = false) {
  if (metadata) return yield* exportWorkspace(message, label, members, roots, live);
  if (!members) return yield* exportFile(message, label);
  const files = [];
  let input;
  for (const path of [...members].sort()) {
    const file = yield* exportFile(message, path, members);
    if (input !== undefined && input !== file.input) throw new Error('different assignment in file set');
    input = file.input;
    files.push({base64:file.base64, path:'/' + path});
  }
  const data = Buffer.from(JSON.stringify(files));
  return {path:label, format:'file-set-v1', input, bytes:data.length,
    sha256:createHash('sha256').update(data).digest('hex'), base64:data.toString('base64')};
}

export async function gatewayBatch(socket, tasks, requestBase, saveProgress, sample, reconnect) {
  const byText = new Map(tasks.map((t, i) => [t.prompt, i]));
  if (byText.size !== tasks.length) throw new Error('concurrent requests need distinct task IDs in their prompts');
  const results = tasks.map(t => ({ id: t.id, message: null, reply: null, elapsed_ns: null }));
  const messages = new Map(), submitted = new Set(), pendingMessages = new Set(), transfers = new Map();
  const finished = new Set();
  let nextRequest = requestBase + tasks.length + 1;
  const command = (request, command) => socket.send(JSON.stringify({request, command}));
  sample?.('start');
  const started = process.hrtime.bigint();
  const uploads = new Map();
  const discards = new Map();
  let history = null, disconnectedBeforeReady = 0;
  function clock(index, event) {
    const task = tasks[index];
    if (task.session_clock) appendFileSync(task.session_clock, `${task.id} ${event} ${process.hrtime.bigint()}\n`);
  }
  async function advanceUpload(state) {
    while (!state.exhausted && state.pending < (state.accepted ? state.window : 1)) {
      const step = await state.reader.next();
      if (step.done) {
        state.exhausted = true;
        break;
      }
      const key = nextRequest++;
      uploads.set(key, state);
      state.pending++;
      command(key, step.value);
    }
    if (state.exhausted && state.pending === 0) {
      submitted.add(state.id);
      pendingMessages.add(state.id);
      if (tasks.length === 1 && process.env.Q1_STAGE_DIAGNOSTIC === '1') sample?.('attachment_ready');
      command(state.id, {type: 'message', text: state.text, upload: {id: state.id, files: state.files}});
      clock(state.id - requestBase - 1, 'sent');
    }
  }
  // uploads.rs reserves the whole file on its first chunk, including the
  // UTF-8 path and 256 bytes of bookkeeping. A message consumes its draft.
  const reservations = new Map();
  let staged = 0;
  // Replicated tasks reference the same immutable input set. Each message
  // still uploads its own files and receives its own acknowledgements.
  let lastAttachments, lastFiles;
  const toSubmit = tasks.map((_, index) => index).reverse();
  async function submitReady() {
    while (toSubmit.length) {
      const nextTask = toSubmit.at(-1);
      const task = tasks[nextTask], id = requestBase + nextTask + 1;
      const wire = inlineEnvelope(id, task.prompt, task.attachments);
      if (wire !== null) {
        submitted.add(id);
        pendingMessages.add(id);
        socket.send(wire);
        clock(nextTask, 'sent');
      } else {
        if (!task.attachments?.length) throw new Error('browser message exceeds 64 KiB');
        const size = task.attachments.reduce((n, f) =>
          n + (f.bytes?.length ?? 0) + Buffer.byteLength(f.path) + 256, 0);
        // A single oversized draft still gets the real gateway rejection.
        if (reservations.size && staged + size > stagingLimit) return;
        staged += size;
        reservations.set(id, size);
        if (task.attachments !== lastAttachments) {
          lastFiles = task.attachments.map(f => ({path: f.path, kind: f.kind, mode: f.mode,
            blob: new Blob([ArrayBuffer.isView(f.bytes) ? f.bytes : Uint8Array.from(f.bytes ?? [])])}));
          lastAttachments = task.attachments;
        }
        await advanceUpload({id, text: task.prompt, files: lastFiles.length, reader: attachmentChunks(id, lastFiles),
          window: attachmentWindow(size), pending: 0, accepted: false, exhausted: false, failed: false});
      }
      toSubmit.pop();
    }
  }
  async function releaseDraft(id) {
    if (!reservations.has(id)) return;
    staged -= reservations.get(id);
    reservations.delete(id);
    await submitReady();
  }
  await submitReady();
  if (saveProgress) await saveProgress(results);

  function finish(row) {
    if (row.observer_disconnects) {
      row.observer_finished = true;
    } else {
      row.start_ns = Number(started);
      row.end_ns = Number(process.hrtime.bigint());
      row.elapsed_ns = row.end_ns - row.start_ns;
    }
    finished.add(row);
    if (finished.size === tasks.length) sample?.('end');
  }
  function advance(row, reader, values, stage) {
    let result;
    try {
      result = reader.next(values);
    } catch (error) {
      if (tasks.length === 1) throw error;
      // A response to this export belongs to one handoff. Its bytes never
      // reach the checker unless every manifest and chunk check succeeds.
      row.delivery_error = 'invalid gateway ' + stage + ' result';
      finish(row);
      return;
    }
    if (result.done) {
      row.file = result.value;
      finish(row);
    } else {
      const request = nextRequest++;
      transfers.set(request, {row, reader, command: result.value});
      if (!history) command(request, result.value);
    }
  }

  const pendingDivergences = new Map();
  async function seal(receipt) {
    const index = messages.get(receipt.message);
    if (index === undefined) {
      pendingDivergences.set(receipt.message, receipt);
      return;
    }
    const row = results[index];
    if (tasks[index].id !== receipt.lane || finished.has(row) || row.reply !== null) return;
    row.fixed_divergence = receipt;
    row.delivery_error = receipt.state === 'missing_delivery' ? receipt.reason :
      'registered tool result diverged at round ' + receipt.round;
    clock(index, 'diverged');
    finish(row);
    if (saveProgress) await saveProgress(results);
  }
  let earlyStop;
  while (history || pendingMessages.size || discards.size || finished.size < tasks.length) {
    let e;
    if (earlyStop && messages.has(earlyStop.message)) {
      e = earlyStop;
      earlyStop = null;
    } else {
      let incoming;
      try { incoming = await socket.receive(); }
      catch (error) {
        if (!(error instanceof GatewaySocketClosed)) throw error;
        const interrupted = results.filter(row => !finished.has(row));
        for (const row of interrupted) row.observer_disconnects = (row.observer_disconnects ?? 0) + 1;
        // Drafts and replies to commands belong to a single connection. Only
        // restage a draft when its user message has never been sent.
        for (const state of new Set(uploads.values())) {
          if (!state.failed) toSubmit.push(state.id - requestBase - 1);
        }
        for (const id of pendingMessages) {
          const row = results[id - requestBase - 1];
          if (!row.message) row.submission_unconfirmed = true;
        }
        uploads.clear();
        discards.clear();
        pendingMessages.clear();
        reservations.clear();
        staged = 0;
        if (saveProgress) await saveProgress(results);
        if (!reconnect || ++disconnectedBeforeReady > 3) throw error;
        history = new Set(messages.keys());
        socket = await reconnect();
        for (const row of interrupted) row.observer_reconnects = (row.observer_reconnects ?? 0) + 1;
        if (saveProgress) await saveProgress(results);
        continue;
      }
      if (incoming?.[fixedDivergence]) {
        await seal(incoming[fixedDivergence]);
        continue;
      }
      e = JSON.parse(incoming);
    }
    if (history && e.type === 'ready') {
      if (history.size) throw new Error('reconnected gateway is missing known original messages');
      history = null;
      disconnectedBeforeReady = 0;
      // These are reads of the handoff pinned to the original message. The
      // iterator advances only after validating the matching command result.
      for (const [request, transfer] of transfers) command(request, transfer.command);
      await submitReady();
      continue;
    }
    if (e.type === 'error') {
      const upload = uploads.get(e.request);
      if (upload) {
        uploads.delete(e.request);
        upload.pending--;
        if (upload.failed) continue;
        upload.failed = true;
      }
      const transfer = transfers.get(e.request);
      const submission = pendingMessages.delete(e.request);
      if (!upload && !submission && !transfer) throw new Error('gateway rejected an uncorrelated browser command');
      const id = upload?.id ?? e.request;
      const row = transfer?.row ?? results[id - requestBase - 1];
      if (finished.has(row)) throw new Error('gateway rejected an already finished request');
      if (transfer) {
        transfers.delete(e.request);
        row.delivery_error = 'gateway rejected ' + transfer.command.type;
      } else {
        row.upload_error = {request: e.request, command: upload ? 'attachment_chunk' : 'message', reason: e.reason};
      }
      finish(row);
      if (saveProgress) await saveProgress(results);
      if (tasks.length === 1) throw new Error('gateway rejected the browser command');
      if (!transfer && reservations.has(id)) {
        // The server can hold earlier chunks even after rejecting a later
        // one. Wait for its discard acknowledgement before reusing the space.
        const request = nextRequest++;
        discards.set(request, id);
        command(request, {type: 'discard_upload', upload: id});
      }
      continue;
    }
    if (e.type === 'result' && discards.has(e.request)) {
      if (e.values?.length !== 0) throw new Error('unexpected discard acknowledgement');
      const id = discards.get(e.request);
      discards.delete(e.request);
      await releaseDraft(id);
      continue;
    }
    if (e.type === 'quality-stop' && !messages.has(e.message)) {
      earlyStop = e;
      continue;
    }
    if (e.type === 'result' && uploads.has(e.request)) {
      const state = uploads.get(e.request);
      uploads.delete(e.request);
      state.pending--;
      if (state.failed) continue;
      if (e.values?.length !== 0) throw new Error('unexpected attachment acknowledgment');
      state.accepted = true;
      await advanceUpload(state);
      continue;
    }
    if (e.type === 'result' && transfers.has(e.request)) {
      const {row, reader, command: sent} = transfers.get(e.request);
      transfers.delete(e.request);
      if (row.export_stage && sent.type === 'files' && Array.isArray(e.values)) {
        row.export_stage = 'received-manifest';
        const task = tasks[results.indexOf(row)];
        const declared = task.delivery_paths ?? [task.delivery_path];
        const paths = new Set((e.values ?? []).map(v => {
          if (!sent.metadata) return v?.value;
          try { return JSON.parse(v.value).path; } catch { return null; }
        }));
        if (!task.model_stops || !sent.metadata) row.missing_paths = declared.filter(path => !paths.has(path));
        if (saveProgress) await saveProgress(results);
      }
      advance(row, reader, e.values, sent.type);
      if (row.file && row.export_stage) row.export_stage = 'complete';
      if (finished.has(row) && saveProgress) await saveProgress(results);
      continue;
    }
    if (e.type === 'result' && pendingMessages.delete(e.request)) {
      if (e.values?.length !== 0) throw new Error('unexpected result for user message');
      await releaseDraft(e.request);
    }
    if (e.type === 'original' && byText.has(e.text)) {
      const index = byText.get(e.text);
      if (!submitted.has(requestBase + index + 1)) continue;
      const row = results[index];
      if (!/^message_[a-f0-9]{32}$/.test(e.message) || (row.message && row.message !== e.message))
        throw new Error('original message identity changed');
      row.message = e.message;
      history?.delete(e.message);
      delete row.submission_unconfirmed;
      if (messages.has(e.message) && messages.get(e.message) !== index)
        throw new Error('gateway assigned an original message to two tasks');
      messages.set(e.message, index);
      const first = pendingDivergences.get(e.message);
      if (first) {
        pendingDivergences.delete(e.message);
        await seal(first);
      }
    }
    const index = messages.get(e.message);
    const row = results[index];
    const qualityStop = row && tasks[index].model_stops && e.type === 'quality-stop';
    if (qualityStop && row.reply === null) {
      row.model_stop_before_projection = true;
      if (!e.delivery_error) {
        if (saveProgress) await saveProgress(results);
        continue;
      }
    }
    if (row && !finished.has(row) && (qualityStop || (e.type === 'projection' && e.kind === 'reply')) &&
        typeof e.text === 'string' && row.reply === null) {
      if (history) row.reply_from_history = true;
      clock(index, history ? 'history_reply' : 'reply');
      row.reply = e.text;
      const path = tasks[index].delivery_path;
      if (path && !tasks[index].model_stops && row.reply !== 'complete') {
        row.script_error = 'file task ended without the scripted completion';
        finish(row);
      } else if (path) {
        const task = tasks[index];
        if (task.model_stops) {
          const digest = createHash('sha256').update(row.reply).digest('hex');
          try {
            await access(resolve(task.model_stops, task.id + '-' + digest));
          } catch (error) {
            if (error.code !== 'ENOENT') throw error;
            // The configured runner redacts guest errors. Preserve the stage
            // and a digest without recording the unaccepted reply as an answer.
            row.export_stage = 'reply_without_model_stop';
            row.projection_sha256 = digest;
            if (row.reply.startsWith('重新分工已达上限，本次请求已结束。')) {
              row.projection_status = 'assignment_limit';
            }
            row.reply = null;
            row.delivery_error = 'gateway reply lacks a completed model stop';
            finish(row);
            if (saveProgress) await saveProgress(results);
            if (tasks.length === 1) throw new Error(row.delivery_error);
            continue;
          }
          if (qualityStop && e.delivery_error) {
            row.delivery_error = e.delivery_error;
            row.export_stage = 'unpublished';
            finish(row);
            if (saveProgress) await saveProgress(results);
            continue;
          }
        }
        const {delivery_paths, workspace_metadata, workspace_roots} = tasks[index];
        if (task.model_stops) row.export_stage = 'requested-manifest';
        advance(row, exportDelivery(e.message, path, delivery_paths, workspace_metadata, workspace_roots, !!task.model_stops));
      } else {
        finish(row);
      }
      if (saveProgress) await saveProgress(results);
    }
  }
  return results;
}

export function restoreAttachments(spec) {
  for (const task of spec.tasks) {
    if (!Object.hasOwn(task, 'attachment_set')) continue;
    const index = task.attachment_set;
    if (!Number.isSafeInteger(index) || index < 0 || !Array.isArray(spec.attachment_sets?.[index])) {
      throw new Error('invalid task attachment set');
    }
    task.attachments = spec.attachment_sets[index];
    delete task.attachment_set;
  }
  return spec;
}

async function main(archive) {
  const spec = restoreAttachments(JSON.parse(await readFile(process.argv[2], 'utf8')));
  const timing = process.env.AGENT_OS_STRUCTURAL_GATEWAY === '1' && spec.public_outputs;
  const auditFile = spec.env?.Q1_TOOL_AUDIT_FILE;
  const tools = labels(), inputs = labels();
  let host, interruption;
  const smp = spec.guest_vcpus ?? 8;
  const entry = timing ? 'terminal-gateway-timing' : spec.scene || 'web-gateway';
  const scenario = { network: true, guestProbes: entry !== 'web-gateway', smp, memoryMiB: spec.guest_memory_mib ?? 4096, diskMiB: 1024,
    onHostStats: stats => { host = stats; }, onBootFailure: receipt => { interruption = receipt; },
    async runSequence(boot) {
    return boot(entry, async guest => {
      let effectiveAtBoot = null, roster;
      for (;;) {
        const line = await guest.expectLine(/^webgw: (?:ready$|workers )|^m4 demo \{.*"kind":"mechanisms"/);
        if (line === 'webgw: ready') break;
        if (line.startsWith('webgw: workers ')) {
          roster = JSON.parse(line.slice('webgw: workers '.length));
          continue;
        }
        if (effectiveAtBoot !== null) throw new Error('duplicate gateway mechanism snapshot');
        effectiveAtBoot = JSON.parse(line.slice(8)).effective;
        if (spec.public_outputs) await writeFile(spec.public_outputs + '.mechanisms.log', line + '\n');
      }
      if (process.env.JOINT_CALIBRATION_GATE) {
        const gate = process.env.JOINT_CALIBRATION_GATE;
        for (const [signal, ack] of [['ready', 'verify'], ['confirmed', 'release']]) {
          await writeFile(resolve(gate, signal + '.tmp'), JSON.stringify(await guest.vcpuThreads()));
          await rename(resolve(gate, signal + '.tmp'), resolve(gate, signal));
          for (;;) {
            try { await readFile(resolve(gate, ack)); break; }
            catch (error) { if (error.code !== 'ENOENT') throw error; }
            await new Promise(done => setTimeout(done, 25));
          }
        }
      }
      if (spec.file_delivery) {
        if (roster?.workers?.length !== spec.tasks.length ||
            new Set(roster.workers).size !== spec.tasks.length ||
            !roster.workers.every(id => /^agent_[0-9a-f]{32}$/.test(id)))
          throw new Error('named workers missing from boot roster');
        spec.tasks.forEach((task, i) => { task.prompt = '@' + roster.workers[i] + ': ' + task.prompt; });
        if (spec.public_outputs) await writeFile(spec.public_outputs + '.workers.json', JSON.stringify(roster));
      }
      if (spec.env.Q1_SESSION_CLOCK) {
        for (const task of spec.tasks) task.session_clock = spec.env.Q1_SESSION_CLOCK;
      }
      const recoverable = spec.env.Q1_RECOVER_OBSERVER === '1';
      const connect = async () => {
        for (let attempt = 0; ; attempt++) {
          try { return await guest.websocket('/ws/v1', {recoverable}); }
          catch (error) {
            if (!recoverable || !(error instanceof GatewaySocketClosed) || attempt >= 2) throw error;
            await new Promise(done => setTimeout(done, 100 * 2 ** attempt));
          }
        }
      };
      const socket = await connect();
      let rows;
      const saveProgress = rows => archive.checkpoint(spec.public_outputs, rows);
      try {
        const sample = await vcpuWindow(spec.env, smp, guest.vcpuThreads);
        const diagnostics = spec.env.Q1_FIXED_DIVERGENCES && {
          path:spec.env.Q1_FIXED_DIVERGENCES, script:spec.env.Q1_FIXED_SCRIPT
        };
        rows = await gateway(socket, spec.tasks, saveProgress, sample, diagnostics, recoverable && connect);
      }
      finally { socket.close(); }
      // A reply can start another background model request. Let the local smoke
      // peer finish receiving it before destroying its TLS connection at quit.
      if (spec.env.Q1_SMOKE_DRAIN_MS) await new Promise(done => setTimeout(done, Number(spec.env.Q1_SMOKE_DRAIN_MS)));
      if (spec.drain_url && !rows.some(row => row.fixed_divergence)) {
        const idle = await fetch(spec.drain_url, { signal: AbortSignal.timeout(spec.timeout_s * 1000) });
        if (!idle.ok) throw new Error(`model drain returned HTTP ${idle.status}`);
      }
      if (spec.drain_url) await writeFile(spec.public_outputs + '.quit-ns', String(process.hrtime.bigint()));
      await guest.sendLine('quit');
      const lines = await guest.serialMatching(/^m4 demo \{|^m4-demo: ok$/);
      const complete = lines.at(-1) === 'm4-demo: ok';
      const serial = lines.filter(l => l.startsWith('m4 demo {'));
      const trace = serial.map(l => JSON.parse(l.slice(8)));
      await writeHandoffCauses(spec, trace, serial);
      const effective = effectiveAtBoot ?? trace.find(r => r.kind === 'mechanisms')?.effective ?? null;
      return rows.map(r => {
        const counts = mechanisms(trace, r.message, rows.length, complete);
        if (spec.env.Q1_TOOL_AUDIT === '1') counts.tool_audit = toolAudit(trace, r.message, complete);
        return {...r, effective, mechanisms: counts};
      });
    }, { env: spec.env, files: spec.boot_files });
  } };
  // A checkpoint can expire during boot as well as while a worker is waiting
  // for a tool. Abort the whole scenario so its QEMU process is reaped.
  const controller = new AbortController();
  const stops = spec.tasks.length === 1 && spec.tasks[0].model_stops;
  let checkpointWatcher;
  if (stops) {
    const file = 'checkpoint-stop.json';
    async function check() {
      try {
        const halt = JSON.parse(await readFile(resolve(stops, file), 'utf8'));
        controller.abort(new Error('quality checkpoint: ' + halt.reason));
      } catch (error) {
        if (error.code !== 'ENOENT') controller.abort(error);
      }
    }
    checkpointWatcher = watch(stops, (_event, changed) => { if (changed === file) void check(); });
    checkpointWatcher.on('error', error => controller.abort(error));
    await check();
  }
  try {
    return await runScenario('q1-cli', scenario, { cwd: root, signal: controller.signal,
      runner: process.env.AGENT_OS_TEST_QEMU_RUNNER || resolve(root, 'tools/run-qemu.sh'),
      timeoutMs: spec.timeout_s * 1000, config: spec.config, kernel: spec.kernel,
      onEvidence: timing || auditFile ? (_name, kind, line) => {
        if (kind !== 'serial') return;
        if (auditFile && line.startsWith('m4 demo {')) {
          const record = JSON.parse(line.slice(8));
          const event = record.input && auditEvent(record, tools);
          if (event) appendFileSync(auditFile, JSON.stringify({input: inputs(record.input), ...event}) + '\n');
        }
        if (timing && /^(model-stage(?:-columns)? |terminal-timing |d53 (?:group|websocket) )/.test(line))
          appendFileSync(timing + '.timing.log', line + '\n');
      } : undefined });
  } finally {
    checkpointWatcher?.close();
    if (spec.env.Q1_SESSION_CLOCK) appendFileSync(spec.env.Q1_SESSION_CLOCK, `-1 stopped ${process.hrtime.bigint()}\n`);
    if (host && spec.host_stats) await writeFile(spec.host_stats, JSON.stringify(host));
    if (interruption && spec.host_stats) {
      await writeFile(resolve(spec.host_stats, '../observer-exit.json'), JSON.stringify(interruption));
    }
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) {
  const dir = await mkdtemp(resolve(process.env.Q1_ARCHIVE_TMPDIR || tmpdir(), 'q1-deliveries-'));
  try {
    const archive = new RowArchive(dir, process.env.Q1_CHECKPOINT_PACK);
    await archive.stdout(await main(archive));
  }
  catch (err) { console.error(err.message); process.exitCode = 1; }
  finally { await rm(dir, {recursive: true, force: true}); }
}
