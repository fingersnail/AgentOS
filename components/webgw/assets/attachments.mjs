const limit = 65536;
const chunkSize = 32768;
const encoder = new TextEncoder();
const decoder = new TextDecoder();
const alphabet = encoder.encode("ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/");
export const stagingLimit = 64 * 1024 * 1024;

// Keep at most 15 extra chunks in flight across drafts that fit in staging.
export function attachmentWindow(stagedBytes) {
  return 1 + Math.floor(15 * Math.min(stagedBytes, stagingLimit) / stagingLimit);
}

// Even a zero byte needs two characters in a JSON byte array (digit and comma).
export function inlineEnvelope(request, text, attachments) {
  if (attachments?.reduce((n, f) => n + (f.bytes?.length ?? 0), 0) > limit / 2) return null;
  const command = attachments?.length ? {type: "message", text, attachments} : {type: "message", text};
  const wire = JSON.stringify({request, command});
  return encoder.encode(wire).length <= limit ? wire : null;
}

function encodeChunk(bytes) {
  if (typeof bytes.toBase64 === "function") return bytes.toBase64();

  // Older engines accept only strings in btoa. Encode complete triples directly
  // to ASCII so a 32 KiB chunk never becomes 32,768 function arguments.
  const end = bytes.length - bytes.length % 3;
  const ascii = new Uint8Array(end / 3 * 4);
  for (let i = 0, j = 0; i < end; i += 3) {
    const bits = (bytes[i] << 16) | (bytes[i + 1] << 8) | bytes[i + 2];
    ascii[j++] = alphabet[bits >>> 18];
    ascii[j++] = alphabet[(bits >>> 12) & 63];
    ascii[j++] = alphabet[(bits >>> 6) & 63];
    ascii[j++] = alphabet[bits & 63];
  }
  const tail = bytes.subarray(end);
  return decoder.decode(ascii) + btoa(String.fromCharCode(...tail));
}

export async function* attachmentChunks(upload, files) {
  for (const [file, {path, blob, kind, mode}] of files.entries()) {
    let offset = 0;
    do {
      const bytes = new Uint8Array(await blob.slice(offset, offset + chunkSize).arrayBuffer());
      const data = encodeChunk(bytes);
      yield {type: "attachment_chunk", upload, file, path, kind, mode, size: blob.size, offset, data};
      offset += bytes.length;
    } while (offset < blob.size);
  }
}

export async function sendAttachmentChunks(upload, files, send) {
  const window = attachmentWindow(files.reduce((n, file) => n + file.blob.size, 0));
  let batchSize = 1; // Wait for the gateway to reserve this draft.
  let batch = [];
  for await (const chunk of attachmentChunks(upload, files)) {
    batch.push(chunk);
    if (batch.length === batchSize) {
      await Promise.all(batch.map(send));
      batch = [];
      batchSize = window;
    }
  }
  await Promise.all(batch.map(send));
}
