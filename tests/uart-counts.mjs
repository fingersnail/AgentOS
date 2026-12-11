// Count the launcher UART stream before line decoding, including CR/LF and a final partial line.
const pathRecord = /^(model(?:-|$)|tool(?:-|$)|handoff|projection|display|interaction|reply|timing|mechanism$|task-mechanisms|failure|inspection-repair)/;
const pathPrefix = /^(?:model(?:[ :.-]|$)|tool(?:[ :.-]|$)|handoff\b|projection\b|m5 record\b|m4 timing\b)/i;

function source(line) {
  if (line.startsWith('m4 demo ')) {
    try {
      const record = JSON.parse(line.slice(8));
      return {name:'m4 demo ' + record.kind, hot:pathRecord.test(record.kind)};
    } catch { return {name:'m4 demo <invalid>', hot:true}; }
  }
  return {name:line.match(/^[^\s:{]+(?: [^\s:{]+)?/)?.[0] ?? '<empty>', hot:pathPrefix.test(line)};
}

export function uartCounts(chunks, quitAt, tasks) {
  const bytes = Buffer.concat(chunks);
  const result = {tasks, bytes:bytes.length, lines:0, startup:0, runtime:0, shutdown:0,
    begin:0, end:0, ready:false, stopped:false, forbidden:{}, sources:{}};
  const marks = new Set();
  const add = (counts, key) => { counts[key] = (Object.hasOwn(counts,key) ? counts[key] : 0) + 1; };
  for (let start = 0; start < bytes.length;) {
    const lf = bytes.indexOf(10, start);
    const end = lf === -1 ? bytes.length : lf;
    const line = bytes.toString('utf8', start, end).replace(/\r$/, '');
    const phase = !result.ready ? 'startup' : quitAt !== null && start >= quitAt ? 'shutdown' : 'runtime';
    result[phase]++;
    result.lines++;
    const {name, hot} = source(line);
    add(result.sources, phase + ' ' + name);
    const marker = /^collection (begin|end) (0|[1-9]\d*)$/.exec(line);
    if (marker) {
      const [, kind, id] = marker;
      if (phase !== 'runtime' || Number(id) >= tasks || marks.has(kind + id) ||
          (kind === 'begin' && marks.has('end' + id))) add(result.forbidden, name);
      marks.add(kind + id);
      result[kind]++;
    } else if (hot || phase === 'runtime') add(result.forbidden, name);
    if (line === 'webgw: ready') result.ready = true;
    if (line === 'm4-demo: ok' && phase === 'shutdown') result.stopped = true;
    start = end + 1;
  }
  return result;
}

export function checkUartRun(r) {
  const failures = [];
  if (!r.ready || !r.stopped) failures.push('incomplete boot/quit boundaries');
  if (r.runtime > 2 * r.tasks) failures.push(r.runtime + ' runtime lines for ' + r.tasks + ' tasks');
  if (Object.keys(r.forbidden).length) failures.push('UART sources ' + JSON.stringify(r.forbidden));
  if (failures.length) throw new Error(r.tasks + ' tasks: ' + failures.join(', '));
}

export function checkUart([single, batch]) {
  const failures = [];
  for (const r of [single, batch]) {
    try { checkUartRun(r); } catch (error) { failures.push(error.message); }
  }
  for (const phase of ['startup','shutdown']) {
    if (single[phase] !== batch[phase]) failures.push(phase + ' lines ' + single[phase] + ' vs ' + batch[phase]);
  }
  if (failures.length) throw new Error(failures.join('\n'));
}
