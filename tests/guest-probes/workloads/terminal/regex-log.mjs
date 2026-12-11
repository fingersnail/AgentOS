import assert from 'node:assert/strict';
import {write, read, python} from './tools.mjs';

export function patternText() {
  const octet = '(?:25[0-5]|2[0-4][0-9]|1[0-9]{2}|[1-9]?[0-9])';
  const ip = octet + '(?:\\.' + octet + '){3}';
  const day = '(?:(?:01|03|05|07|08|10|12)-(?:0[1-9]|[12][0-9]|3[01])|' +
    '(?:04|06|09|11)-(?:0[1-9]|[12][0-9]|30)|02-(?:0[1-9]|[12][0-9]))';
  const left = '(?<![^\\W_])', right = '(?![^\\W_])';
  // Group 1 is the only capture. Greedy line-local scanning selects the last valid date.
  const pattern = '^(?=[^\\n]*' + left + '(?<![0-9]\\.)' + ip + '(?!\\.[0-9])' + right + ')' +
    '[^\\n]*' + left + '([0-9]{4}-' + day + ')' + right;
  return pattern + '\n';
}

export const selfCheck = `import re
pattern = open('/app/regex.txt').read().strip()
cases = [
    ('1.2.3.4 2023-01-01 2024-02-29 2025-04-31', ['2024-02-29']),
    ('2023-04-30 (255.0.19.12).', ['2023-04-30']),
    ('01.2.3.4 2022-01-02\\n256.1.1.1 2020-01-01', []),
    ('x1.2.3.4 1999-03-18\\n127.0.0.1 x1999-03-18', []),
    ('1.2.3.4 without date\\nno address 2024-10-04', []),
]
for text, expected in cases:
    assert re.findall(pattern, text, re.MULTILINE) == expected, text
print('regex-ok')`;

export default function* regexLog(_input, _env, compact) {
  yield* write('/app/regex.txt', patternText());
  const output = yield* python(selfCheck, compact);
  assert.equal(output.trim(), 'regex-ok');
  return yield* read('/app/regex.txt');
}
