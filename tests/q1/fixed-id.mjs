// The original provider hashes json.dumps(normalized_request(...)). For the
// compact UTF-8 integer-valued JSON emitted by the guest, compute those same
// bytes here. Other JSON encodings and number spellings use the Python encoder.
import {createHash} from 'node:crypto';

const schemas = new WeakMap();
const escapes = new Map();
const unsupported = Symbol('use the recording encoder');

function quoted(value) {
  return JSON.stringify(value).replace(/[\u007f-\uffff]/g, ch => {
    if (!escapes.has(ch)) escapes.set(ch, '\\u' + ch.charCodeAt(0).toString(16).padStart(4, '0'));
    return escapes.get(ch);
  });
}

function pythonValue(value) {
  if (typeof value === 'string') return quoted(value);
  if (typeof value === 'number' && !Number.isSafeInteger(value)) throw unsupported;
  if (value === null || typeof value !== 'object') return JSON.stringify(value);
  if (Array.isArray(value)) return '[' + value.map(pythonValue).join(', ') + ']';
  return '{' + Object.entries(value).map(([k, v]) => quoted(k) + ': ' + pythonValue(v)).join(', ') + '}';
}

function schemaBytes(tools) {
  let bytes = schemas.get(tools);
  if (!bytes) {
    bytes = {compact: Buffer.from(JSON.stringify(tools)), normalized: Buffer.from(pythonValue(tools), 'ascii')};
    schemas.set(tools, bytes);
  }
  return bytes;
}

// Across turns the guest appends messages to the same prompt. Keep a SHA
// checkpoint before the closing bracket, along with the exact input on either
// side. Every new turn still hashes its new messages and the full trailing schema.
export function normalizedId(wire, {source, body}, history) {
  try {
    if (wire.length > 256 * 1024 || wire[0] !== 123) return null;
    const appended = history.appended;
    if (appended?.source === source && history.layout.model === body.model
        && JSON.stringify(appended.added) === appended.text) {
      const p = history.layout;
      const hash = p.hash.copy().update(', ' + pythonValue(appended.added).slice(1,-1), 'ascii');
      history.layout = {...p, before:wire.subarray(0, appended.end), source, hash};
      return hash.copy().update(p.tail).digest('hex').slice(0, 24);
    }
    const schema = Array.isArray(source.tools) ? schemaBytes(source.tools) : null;
    let offset = 1, messageEnd = 0, first = true;
    // Exact round trip guards against duplicate keys, reordered numeric keys,
    // rounded integers and source floats such as 1.0 that JS would emit as 1.
    for (const [key, value] of Object.entries(source)) {
      const field = Buffer.from((first ? '' : ',') + JSON.stringify(key) + ':');
      if (!wire.subarray(offset, offset + field.length).equals(field)) return null;
      offset += field.length;
      const bytes = key === 'tools' && schema ? schema.compact : Buffer.from(JSON.stringify(value));
      if (!wire.subarray(offset, offset + bytes.length).equals(bytes)) return null;
      offset += bytes.length;
      if (key === 'messages' && Array.isArray(value) && value.length) messageEnd = offset - 1;
      first = false;
    }
    if (offset + 1 !== wire.length || wire[offset] !== 125) return null;

    const keys = Object.keys(body);
    const fields = keys.map(key => {
      let value;
      if (key === 'tools' && schema) value = schema.normalized.toString('ascii');
      else value = key === 'temperature' ? '0.0' : pythonValue(body[key]);
      return quoted(key) + ': ' + value;
    });
    const hash = createHash('sha256');
    if (!messageEnd) return hash.update('{' + fields.join(', ') + '}', 'ascii').digest('hex').slice(0, 24);
    const index = keys.indexOf('messages');
    hash.update('{' + fields.slice(0, index+1).join(', ').slice(0, -1), 'ascii');
    const remaining = fields.slice(index+1);
    const tail = Buffer.from(']' + (remaining.length ? ', ' + remaining.join(', ') : '') + '}', 'ascii');
    history.layout = {before:wire.subarray(0, messageEnd), after:wire.subarray(messageEnd),
      source, model:body.model, hash, tail};
    return hash.copy().update(tail).digest('hex').slice(0, 24);
  } catch (err) {
    if (err === unsupported) return null;
    throw err;
  }
}
