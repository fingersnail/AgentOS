import { createReadStream, createWriteStream } from 'node:fs';
import { appendFile, rename, rm, writeFile } from 'node:fs/promises';
import { basename, join } from 'node:path';
import { pipeline } from 'node:stream/promises';

// Completed deliveries are immutable. Keep their compact JSON on disk while
// the observer continues updating clocks and other fields in the same row.
export class RowArchive {
  constructor(directory, checkpointPack) {
    this.pack = checkpointPack ?? join(directory, 'files');
    this.checkpointPack = checkpointPack;
    this.files = new WeakMap();
    this.end = 0;
  }

  async store(file) {
    if (!file || this.files.has(file)) return;
    const data = Buffer.from(JSON.stringify(file));
    await appendFile(this.pack, data);
    this.files.set(file, [this.end, data.length]);
    this.end += data.length;
    delete file.base64;
  }

  async *segments(rows) {
    yield '[';
    let comma = '';
    for (const row of rows) {
      yield comma;
      comma = ',';
      if (!row.file) {
        yield JSON.stringify(row);
        continue;
      }
      await this.store(row.file);
      yield '{';
      let separator = '';
      for (const [key, value] of Object.entries(row)) {
        if (value === undefined) continue;
        yield separator + JSON.stringify(key) + ':';
        separator = ',';
        if (key === 'file') yield this.files.get(value);
        else yield JSON.stringify(value);
      }
      yield '}';
    }
    yield ']';
  }

  async *chunks(rows) {
    for await (const part of this.segments(rows)) {
      if (typeof part === 'string') yield part;
      else {
        const [start, length] = part;
        yield* createReadStream(this.pack, {start, end: start + length - 1});
      }
    }
  }

  async checkpoint(path, rows) {
    if (!path) {
      for (const row of rows) await this.store(row.file);
      return;
    }
    const tmp = path + '.tmp';
    try {
      if (this.checkpointPack) {
        // Publish offsets only after appending the immutable file. The host
        // restores this exact JSON byte stream even if the guest observer dies.
        const segments = [];
        let literal = '';
        for await (const part of this.segments(rows)) {
          if (typeof part === 'string') literal += part;
          else { segments.push(literal, part); literal = ''; }
        }
        segments.push(literal);
        await writeFile(tmp, segments.length === 1 ? literal :
          JSON.stringify({q1_row_pack: 1, pack: basename(this.pack), segments}));
      } else {
        await pipeline(this.chunks(rows), createWriteStream(tmp));
      }
      await rename(tmp, path);
    } finally {
      await rm(tmp, {force: true});
    }
  }

  async stdout(rows) {
    const chunks = this.chunks(rows);
    await pipeline((async function* () { yield* chunks; yield '\n'; })(), process.stdout);
  }
}
