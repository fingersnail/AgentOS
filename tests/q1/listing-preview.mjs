import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';

const digest = bytes => createHash('sha256').update(bytes).digest('hex');

export function assertListingRegistration(task, plan, round, index, expected) {
  assert(task === 'recover-accuracy-log' && round === 0 && index === 1
    && plan.sha256 === '22e772c501abe63357ee30e4c72b947011a42bfbed0455e6ec5194adb4b9ee5d'
    && plan.round_sha256[round] === 'caf1bdbca860d9fb4127bbde1eba3d98ad85ec8b93a86365a354612536d7a450'
    && expected.listing.snapshot_sha256 === '2455b18adadb83f8f900f80c222c659ec2e3a778d8c6856aac1ab5a5ba0f5454'
    && expected.listing.body_sha256 === '317f091117132bc34311cbf967ee39bd5c44f0c78a54ccf947c7841eda5363cb'
    && expected.listing.recorded_output_sha256 === '7e31fe5bcf513927e0811826f94993711672e7851457c6ced919ec57cdd235b4'
    && expected.preview_sha256 === 'ce56d6182eee227f1502be48c3fb7cec168876cd64b50a7d509903441c810cb3'
    && expected.preview_bytes === 4096 && expected.total_bytes === 5640 && expected.exit_code === 0,
    'unregistered log listing');
}

export function listingReceipt(page, actualTotal, expected) {
  const body = Buffer.from(expected.listing.body_base64,'base64');
  assert.equal(body.length,5375,'registered log body length');
  assert.equal(digest(body),expected.listing.body_sha256,'registered log body digest');
  const offset = page.indexOf('---GENERATOR---\n');
  assert(offset > 0,'missing generator separator');
  const header = page.subarray(0,offset);
  const lines = header.toString('utf8').split('\n');
  assert(lines.length === 6 && lines[5] === '' && /^total [0-9]+$/.test(lines[0]),'directory listing entries');
  const entries = [['.','drwx------'],['..','drwxr-xr-x'],['generator.log','-rw-------',2745],['judge.log','-rw-------',2602]];
  for (let i = 0; i < entries.length; i++) {
    const [name,mode,size] = entries[i];
    const fields = lines[i+1].trim().split(/\s+/);
    assert(fields.length === 9 && fields[0] === mode && fields[8] === name
      && /^[0-9]+$/.test(fields[1]) && Number(fields[1]) >= 1
      && /^[0-9]+$/.test(fields[4]) && (size === undefined || Number(fields[4]) === size)
      && 'Jan Feb Mar Apr May Jun Jul Aug Sep Oct Nov Dec'.split(' ').includes(fields[5])
      && /^[0-9]+$/.test(fields[6]) && Number(fields[6]) >= 1 && Number(fields[6]) <= 31
      && /^(?:(?:[01][0-9]|2[0-3]):[0-5][0-9]|[0-9]{4})$/.test(fields[7]),'directory entry, type, mode or size');
  }
  const output = Buffer.concat([header,body]);
  assert.equal(actualTotal, output.length,'directory and log output size');
  assert.equal(page.length,expected.preview_bytes,'log first page size');
  assert(page.equals(output.subarray(0,expected.preview_bytes)),'log data or separator differs on first page');
  // The registered guest command also verifies bytes beyond the tool's first page.
  return {exit_code:0,preview_sha256:digest(page),recorded_preview_sha256:expected.preview_sha256,
    recorded_total_bytes:expected.total_bytes,output_sha256:digest(output),
    recorded_output_sha256:expected.listing.recorded_output_sha256,body_sha256:expected.listing.body_sha256};
}
