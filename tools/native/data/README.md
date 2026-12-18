# Native data commands

This package provides no_std Rust computation over a sparse workspace. It does
not invoke a host tool, load Linux binaries or implement shell expansion.
The caller owns pipeline scheduling and the filesystem transaction. Give
each process just its named inputs and parent modes. Pass stdout bytes to the
next process as stdin, preserving stderr and the exit status separately.

Use `invoke_native(NativeRequest, wagent_native_protocol::Context)` for
owned bytes. The v1 entry points `invoke(request)` and `execute(&Request)`
remain available. `invoke_with_cancel(request, cancelled)` adds a borrowed
signal to v1. Only unknown command names return None. The strict v1 decoder
rejects extra fields on files and requests, including unused file entries.
The adapter uses canonical absolute workspace paths, owner permissions, padded
base64 and a 1 MiB input/output bound. Missing ancestor metadata implies 0755.
Commit only validated response deltas to the original workspace.

## Discovering inputs

Use `prepare(&argv)` once when a caller stages a sparse request. The plan
borrows the original arguments. `plan.inputs(stdin)` supplies workspace
paths (including scripts and output metadata), the stdin requirement and
an optional SQLite database path and readonly bit. Use `sql::scripts` on
each authorized include for nested SQL. Check parent modes and total limits
during staging. A plan with invalid options needs no file contents and
returns the command error at execution.

Call `plan.invoke(request, context)` with empty argv or the same argv.
This consumes the parsed values. The direct `invoke_native` and v1
interfaces use the same execution path. The dispatcher still controls
workspace access and applies the final effects.

### Streaming an authorized revision or direct redirection

Call `plan.stream()` before staging inputs. The result borrows the plan,
so the dispatcher can still use `inputs` and `invoke` when the workspace
cannot provide a suitable snapshot or destination. The package interprets
all command options. See the runnable examples on
[`Prepared::stream`](src/plan.rs) and [public API tests](tests/prepared.rs).

* For `Some(Stream::Pages(filter))`, resolve `filter.path()` under the
  current directory, check ancestors and read permission, and pin a
  matching file revision. Call `filter.run(pages, cancelled)?` once.
  The result is a native response, including status 1 on a grep miss,
  2 on a grep error and 130 on interruption. Storage errors propagate
  separately. The filter reuses one 32 KiB block. Only a partial grep
  record and bounded output need to survive a refill. A byte count needs
  only the pinned length. File labels, external patterns, locale-dependent
  character counts and multi-column counts use ordinary staging.
* For `Some(Stream::Gunzip { input })`, direct decoding applies only to
  an already opened stdout file with an authorized larger quota. Read
  stdin for `"-"`, otherwise resolve and authorize that single operand.
  Use `codec::gunzip_into(bytes, quota.min(8 * LIMIT), cancelled, sink)`
  and stage the output privately. Publish only after every member passes
  checksum and length validation and the destination still permits the
  write. Ordinary pipes, tests and in-place changes keep the original
  1 MiB policy. A gzip source still has the same 1 MiB limit.
* Once execution begins, propagate errors and cancellation directly.
  Replaying an input after partial consumption can duplicate effects.

## Cooperative interruption

The caller supplies a per-invocation predicate. Its first true result
latches status 130 and the diagnostic `cancelled` and discards all staged
effects and buffered output. A false result at the last check transfers
control to the caller, which still checks before applying changes. The
predicate cannot identify a particular signal or distinguish its source.
The legacy entry points without a predicate run to completion.

* SQLite polls on entry to each VM program and at most every 256 dispatch or
  sorter work units. Snapshot SELECT also polls before fetching pages,
  including inside COUNT. Pass a pinned database via Context.snapshot
  with only side files in the request. Cancellation drops the private
  image without serializing it. See [engine changes](graphitesql/README.md).
* Negative grep matches, sed edits, awk records, diff cells, SPARQL joins
  and jq iterator results use batches of at most 256 operations.
  `grep_stream_with_cancel` checks before pulling another chunk. Its
  streaming sink owns any bytes already delivered.
* Text sort checks before each stable leaf sort of at most 256 rows and
  during merges. DEFLATE and inflation bound input and new output per
  engine call to 16 KiB. wc and tr scan 16 KiB blocks.
* These are progress bounds, with no wall-clock guarantee. A single
  parser, regex, collation, jq iterator advance, scalar function, page
  read, or serialization can run until it returns. In particular a jq
  filter that never yields cannot be interrupted by the outer iterator.
  Limits on SQL input and shell output do not cap VM working memory.

Text operations include grep/egrep/fgrep and rg searches, numeric or pattern
sed ranges, substitutions and in-place edits, byte/line head and tail, wc,
sort, uniq, cut and tr. Records are processed incrementally over the input
buffer except where a command needs all rows (such as sort). The v1
adapter buffers each request and reply. For a pull-based pipeline use
`grep_stream(&argv, chunks, sink)` with a fallible byte sink. It keeps
only an unfinished line across chunks (up to 1 MiB). It stops pulling input
on -q, -m or -l completion or a sink error. Supply named files via execute.
`Counts::update` accepts arbitrary chunks and `Counts::totals` gives the
newline, word, byte and maximum column counts in the C locale. For example,

```rust
use wagent_native_data::{Counts, grep_stream};
let mut wc = Counts::default();
let status = grep_stream(&["grep", "-E", "^err "], [b"er".as_slice(), b"r 2\nok\n"], |b| wc.update(b))?;
assert_eq!(status, 0);
assert_eq!(wc.totals(), [1, 2, 6, 5]);
# Ok::<(), String>(())
```

Numeric sorting compares decimal digits without a floating-point conversion.
C-locale comparisons are used. Rust regex syntax supports common basic operator translations and
extended expressions. grep -o selects the longest of up to 64 top-level
alternatives. Nested choices use the regex engine’s first-match priority.
Backreferences in regex patterns, full GNU extensions,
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

For larger destinations, `codec::gunzip_into(input, budget, cancelled, sink)`
delivers up to 16 KiB per callback and keeps at most 64 KiB of output history
and scratch space. The sink must stage data until all members validate. An
error, including cancellation or sink failure, invalidates the staged output.
The input, command output and ordinary `gunzip` limits remain unchanged.

The public codec module exposes gzip, gunzip and csv_rows. DEFLATE uses
miniz_oxide. Gzip decodes concatenated members and checks the header, data
CRC and uncompressed size. Compression uses deterministic metadata. csvcut
projects columns by name or one-based index. csvjson emits string-valued
objects without automatic type inference. Both use csv-core for quote and
line ending handling. base64 uses the standard padded alphabet.

## SQLite

The sqlite3 command uses the [native GraphiteSQL 0.2 port](graphitesql/README.md)
(blessing license) built without default features. It accepts SQL from argv, stdin and .read, handles multiple
statements, transactions, joins, CTEs, windows, indexes and schema inspection.
The v1 adapter deserializes a checkpointed single-file database in memory and
returns modified SQLite bytes on close. It rolls back open transactions.
Separate WAL or journal files, attachment, VACUUM INTO, extension loading,
host access and most interactive dot commands are unavailable. Planner text,
diagnostics and some SQLite extensions differ from upstream SQLite.

For larger read-only inputs, implement sql::Pages on an authorized pinned
revision and pass it to sql::open_snapshot. Use the returned Connection
to query pages in place. For an argv-based query, call
`sql::execute_snapshot(&req, absolute_path, mode, revision)`. Keep the
database out of req.files and include any .read scripts and parent modes.
The shell checks the request path, file and directory permissions and
refuses writes. The caller supplies a pinned revision. The bounded JSON
adapter alone cannot transport a database larger than the wire limit.
The parser and generator retain their own recursion budgets, so independent
connections can run on distinct carriers. A caller must still budget result
materialization and VM execution in addition to the adapter's byte and
statement limits.

## Record programs and differences

awk parses a bounded pattern/action program or -f source. It supports -F,
-v, BEGIN and END, field and variable assignment, regular expressions, range
patterns, arithmetic, implicit concatenation, comparisons, next, exit, if,
associative arrays, for-in, print, common printf formats, split, substr, index,
match, case conversion, sub and gsub. Input is UTF-8 with newline records.
Array iteration follows key order. Sort outside the command for portable order.
General loops, user functions, external commands, file redirection, custom
record separators and locale-specific formatting are unavailable.

diff compares file or stdin bytes. Normal and unified hunks distinguish an
unterminated final line. Use -L for labels. Without labels v1 has paths but
no timestamps. The middle region after common ends is limited to 8 Mi cells
in the edit matrix. Ambiguous shortest edits can differ from GNU diff.

## RDF

Use rdf::Graph::parse(ttl), graph.triples() and graph.select(query) for
typed results. The sparql command accepts --data FILE (default stdin),
--query FILE or a SELECT expression, and --results tsv or csv. The graph
deduplicates triples and indexes all three positions in first-seen order.
The query engine joins repeated variables, preserves
solution multiplicity, then applies group filters, ordering, projection,
DISTINCT, OFFSET and LIMIT. It supports explicit prefixes, predicate and object lists,
escaped strings, language tags, typed literals, STR, CONTAINS, boolean
comparisons and string operations. Supply absolute IRIs. BASE, nested blank
node lists, collections, inference, OPTIONAL, UNION, aggregate expressions,
property paths, updates and remote endpoints are outside this subset.
No Python bindings are installed by this crate.

## Verification

Run the Rust library tests and build a fresh data probe as documented in
[the native-tools harness](../../../tests/native-tools/README.md).
Run the following as an unprivileged user with a private TMPDIR, Python
3.11+ with SQLite serialize/deserialize and RDFLib 7, GNU text tools,
awk, rg, jq, gzip, the sqlite3 CLI and QEMU. The Python program uses only synthetic data.
Reference tools run in the test process outside the guest.

```sh
python3 -B tools/native/data/tests/differential.py "$SCRATCH/data/probe.elf"
```

Each request boots the real no_std adapter under the harness VM lease.
The test compares streams, status and mutations, checks permission denial
and uses independent SQLite, RDF, CSV and gzip implementations as readers.

For the full AgentOS path build the scenario kernel with
`python3 -B tests/guest-probes/build.py --features model-harness/native-tools`.
Use a private Cargo target and scratch disk directory. Pass the resulting ELF
to `python3 -B tools/native/data/tests/worker.py PATH` on a KVM host.
The launcher reserves two local physical cores or the remote VM lease. The
test opens four private worker assignments via the gateway, checks pipeline
bytes and status, then reopens a SQLite file across commands. A release carrier
has a 64 KiB stack. The compression path allocates codec state on the heap so
the LZ buffer does not consume the entire stack on entry.
