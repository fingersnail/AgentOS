import { createReadStream, createWriteStream } from 'node:fs';
import { rename, rm, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { pipeline } from 'node:stream/promises';

// Completed deliveries are immutable. Keep their compact JSON on disk while
// the observer continues updating clocks and other fields in the same row.
export class RowArchive {
  constructor(directory) {
    this.directory = directory;
    this.files = new WeakMap();
    this.sequence = 0;
  }

  async store(file) {
    if (!file || this.files.has(file)) return;
    const path = join(this.directory, String(this.sequence++));
    await writeFile(path, JSON.stringify(file), {flag: 'wx'});
    this.files.set(file, path);
    delete file.base64;
  }

  async *chunks(rows) {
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
        if (key === 'file') yield* createReadStream(this.files.get(value));
        else yield JSON.stringify(value);
      }
      yield '}';
    }
    yield ']';
  }

  async checkpoint(path, rows) {
    if (!path) {
      for (const row of rows) await this.store(row.file);
      return;
    }
    const tmp = path + '.tmp';
    try {
      await pipeline(this.chunks(rows), createWriteStream(tmp));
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
