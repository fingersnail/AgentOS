# Native data commands

This package provides no_std Rust computation over a sparse workspace. It does
not invoke a host tool, load Linux binaries or implement shell expansion.
The caller owns pipeline scheduling and the filesystem transaction. Give
each process just its named inputs and parent modes. Pass stdout bytes to the
next process as stdin, preserving stderr and the exit status separately.

Use `wagent_native_data::invoke(request)` for the native-tools v1 JSON protocol
or `execute(&Request)` for typed calls. Only unknown command names return None.
The adapter uses canonical absolute workspace paths, owner permissions, padded
base64 and a 1 MiB input/output bound. Missing ancestor metadata implies 0755.
Commit only validated response deltas to the original workspace.

Text operations include grep/egrep/fgrep and rg searches, numeric or pattern
sed ranges, substitutions and in-place edits, byte/line head and tail, wc,
sort, uniq, cut and tr. Records are processed incrementally over the input
buffer except where a command needs all rows (such as sort). This bounded
request API does not model concurrent pipe backpressure. C-locale comparisons
are used. Rust regex syntax supports common basic operator translations and
extended expressions. Backreferences in regex patterns, full GNU extensions,
recursive directory traversal and locale-specific collation are out of scope
for these implementations. Unsupported options return an error.

## Queries and codecs

jq uses the MIT-licensed jaq parser and interpreter with the no_std base
functions and the JSON value type. The adapter processes multiple JSON
values, raw lines, slurp/null input, named variables, sorting, indentation,
raw and compact output. Modules, environment access, OS-dependent filters,
dates and the optional jaq regex/format backends are unavailable. Unsupported
filters report compile errors. The wire adapter caps filter size and output.
It does not preempt evaluation inside the engine. Run untrusted filters only
with a caller capable of enforcing the execution and memory budget.

The public codec module exposes gzip, gunzip and csv_rows. DEFLATE uses
miniz_oxide. Gzip decodes concatenated members and checks the header, data
CRC and uncompressed size. Compression uses deterministic metadata. csvcut
projects columns by name or one-based index. csvjson emits string-valued
objects without automatic type inference. Both use csv-core for quote and
line ending handling. base64 uses the standard padded alphabet.
