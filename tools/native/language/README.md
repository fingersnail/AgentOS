# Native Python command package

Use `owns` and `invoke_native` with the shared protocol. The command and
wheel_plan helpers expose interpreter options and offline wheel selection
for workspace discovery. A sparse caller can match on a borrowed
`Command`, use `PythonOptions::input`, `args`, `search_roots` and
`compile_inputs`, and then consume that same command with
`Command::invoke` and an empty workspace argv. The interpreter resolves
files with the current permissions. Package initialization can change
which child files exist. The v1 and raw entry points select a command
before entering the same VM path. Context supplies the activity cancellation check,
optional Timer, process ID and a fixed database snapshot. Timer is also
re-exported here. Use `Interpreter::new_native` and `execute_native` to keep
a session alive between cells. Each reply reports only new changes. Exit
and activity interruption release the session, including any private
uncommitted transaction.

The `invoke` entry accepts a sparse v1 request as documented in ../core.
`invoke_with_cancel` also accepts a cancellation predicate. Each ordinary
script runs in a fresh interpreter. There is no ELF interpreter, FFI or host
callback for evaluation. All computation in this package
is safe Rust with no_std and alloc. No program stream is generated.

## Current scope

* python and python3 read a script, -c source, standard input or a workspace
  module or regular package with __main__.py (-m). Absolute and relative
  source imports support regular packages with __init__.py. Use -S to
  skip the per-workspace install directory and -E to ignore PYTHONPATH.
  The -B switch is accepted. Local source imports look up
  supplied files starting in the script directory (working directory for
  inline code, stdin and -m), then PYTHONPATH and the workspace site.
  Regular packages resolve children within their own directory. A module
  initializer sees the original arguments to -m. Initializers and the
  running script share mutable sys.argv and sys.path lists. Source and
  py_compile check control flow before executing or publishing a cache.
* The interpreter parses logical lines and evaluates expressions, calls,
  lexical functions, comprehensions, conditionals, loops, exception handlers,
  context-managed files and a subset of builtins. Integers are signed 64 bit.
  This is a Python subset. Unsupported syntax, imports or calls can fail, and
  some signatures, representation details and exceptional behavior differ
  from CPython.
* python -m py_compile validates the supported grammar and emits the native
  interpreter's versioned instruction tree in __pycache__/NAME.wagent-1.pyc.
  A single - reads one filename per line, preserving spaces. Compiler -q
  may precede or follow the filename group. On the first error, earlier
  caches remain available and subsequent files are left untouched.
  Running python PATH.pyc loads the compiled instructions without reading
  the source. Caches carry a SHA-256 checksum for damage detection. Loading
  also checks opcode tags, lengths, nesting, control flow and memory use.
  Sparse callers can use py_compile_inputs(argv, stdin) to discover the
  source, cache directory and target, including existing cache metadata
  needed for recompilation. Caches are executable code. This ABI cannot read or produce CPython
  bytecode. Source inspection and automatic source import cache lookup
  are unavailable in sourceless execution.
* A class body has its own namespace. Source classes can define methods,
  default arguments, instance attributes, initialization, string conversion
  and direct equality or less-than comparisons. Bound methods keep their
  original receiver and function. Inheritance, metaclasses, descriptors,
  custom hashing and general operator overloading are unsupported.
  heapq provides heapify, heappush and heappop on lists. enumerate retains
  iterator state and allocates result pairs only when the loop can keep
  them. Tuple dictionary keys use element equality across calls.
* Range values are immutable and store only their endpoints and step.
  Loops, iterators and slices fetch elements on demand. The 65,536 item
  limit still applies. Conversion to a list allocates its elements.
* The cell VM supports set union and lazy iter(callable, sentinel).
  A binary separator can join byte chunks from these iterators.
  Numeric vectors share mutations between aliases and release their storage
  on the last reference. Object identity checks never invoke vector math.
* The native cvxpy subset minimizes a strictly convex diagonal quadratic
  with optional linear and nonnegative quartic terms and one squared dot
  product. It accepts a single real vector (up to 4096 elements), scalar
  bounds and an optional sum equality. Variable, multiply, sum, power,
  square, sum_squares, Minimize and Problem build the expression graph.
  A bounded dual Newton solve checks residuals before returning a result.
  Other cones, multi-variable models and external solver choices are
  unsupported. Failure to certify a solution raises an error.
* rdflib.Graph parses UTF-8 Turtle files from the supplied workspace.
  SELECT uses the graph's prefixes or explicit PREFIX declarations,
  basic triple patterns, repeated variables, DISTINCT and
  FILTER(CONTAINS(STR(?variable), "text")). The subset accepts IRIs and
  quoted strings with optional language or datatype. Graphs and joins
  each admit at most 8192 rows. It does not implement remote queries,
  inference, OPTIONAL, sorting or arbitrary filter expressions.
* The native NumPy subset infers bool, int64 and float64 for numeric lists.
  Rectangular arrays have one or two dimensions. Contiguous C-order reshape
  and row indexing share their original buffer. A shape may infer one
  dimension with -1. Ragged input, incompatible sizes, zero-width matrices
  and unsupported layouts fail explicitly. Row-wise unique with counts
  preserves numeric values, including signed integers outside byte range.
  On x86-64 without SSE2, dense binary64 sums and products use integer
  significands. Broadcast division computes one reciprocal per divisor,
  then rounds each quotient using the exact remainder. Exceptional operands
  and gradual underflow retain platform operations. Dense broadcasts
  with a positive integer exponent from 3 to 8 can avoid the log/exp
  calculation when a normalized integer product and its error interval
  establish the same rounding as the locked libm. Ambiguous cases and
  inputs outside the proven range use libm directly. When updating libm,
  review its pow implementation and run `python3 -B tests/power_bounds.py`
  from this directory to check the rounding margins.
  Sparse ogrid indexing uses integer slices with up to two axes of at most
  4096 elements each. A single slice produces a vector. A tuple of slices
  produces a tuple of axes. Complex steps are outside this subset.
  Whole-array and masked sums produce native NumPy scalars. Boolean and
  integer sums use signed 64-bit accumulation, floating sums use float64.
  Axis reductions retain an array when a dimension remains. Scalar item()
  and tolist() convert to Python numbers. The installed and built-in
  modules keep their own release identifiers.
* Native math provides scalar arithmetic, elementary functions, vector slice
  fills, Euclidean and vector infinity norms, square systems via pivoted
  elimination, vector dot products and least squares with one right side.
  The thin Jacobi SVD handles rank-deficient and wide matrices within
  limits of 64 on the shorter dimension, 4096 on the longer and 2^20
  on their product times the shorter dimension. NPY input accepts float64
  vectors and matrices in either byte order and C or Fortran storage.
  NPY output uses little-endian C order. Text output uses the default
  numeric format. Object data and pickle loading are rejected. Floating-point results can differ in the low bits.
* Allocation and step guards apply to each invocation. The adapter bounds
  request bytes at 4 MiB and combined decoded file input plus stdin at 2 MiB.
  Workspace files together use at most 16 MiB (16,777,216 bytes), or
  a smaller ceiling supplied by the owner. Replacement counts the current
  version once. Single files and individual streams retain their 2 MiB
  limits. A direct command can keep multiple files resident up to the
  workspace ceiling. A timed native command with an explicit grant and
  a private sink uses a 2 MiB resident transfer window and stages closed
  new regular files in existing directories. Resident and staged bytes
  share the same total. A workspace overflow discards the batch and ends
  a retaining session. Reopening a staged file materializes only that
  file and withdraws its private copy. The owner checks versions
  and quotas and publishes the complete set on success. Owner permission
  bits govern input access and changes.
  Supply files referenced by a script as well as the script itself.
  At synchronous loop boundaries the VM can reuse unreachable container
  slots created inside the loop. It traces references from existing objects,
  scopes and iterator state. Active generators, async tasks and opaque
  backend objects inhibit this collection. It returns only a recycled slot's
  original charge. Later growth is charged conservatively until exit.
  The logical allocation budget is 64 MiB. Each VM has 1,000,000,000
  steps total, including standalone and wire calls. An interactive
  session shares that total across all cells. Coroutines share the enclosing
  VM counter. Each independent Python subprocess starts its own VM. A scheduled native command
  also respects the original absolute deadline and can yield every
  65,536 steps. Scheduling and resumption never replenish the counter.
  The interpreter returns the binding charge on popping an uncaptured
  call frame. Logical allocation guards do not measure allocator overhead.
* Timed native commands can link synchronous nested loops and their
  reachable functions into register instructions. Linking precedes the
  first instruction. Unsupported syntax stays in the tree evaluator.
  Synchronous reductions with scalar results can reuse completed calls
  within a linked region. Keys capture the current scalar fields and flat
  sequences by value. The table is bounded to 4096 entries and charged
  against the region heap. External writes, untracked inputs, nested
  user dispatch and identity tests preclude reuse. Every invocation is
  still metered, including hits. Failed calls never populate the table.
  For local row copies whose uses are proven at link time, short ASCII
  rows can share immutable text until the first write or row iteration.
  The outer list is a snapshot. Each materialized row owns its own copy.
  Pure scans can reuse a completed result if the shape and observed
  comparisons or read cells match, along with all other arguments and
  globals. Only fresh, unaliased container trees can be reconstructed.
  For a direct return of joined rows, a hit copies the current input and
  replays only the positions written, including equal-value stores. A read
  used solely as a store value becomes a dependency when the store runs.
  A thawed tree can be borrowed until collection only if every use of its
  descendants excludes identity, writes and escape. Other callers receive
  fresh containers. The region charges this eight-way table against the
  same heap, with up to 8,192 entries. Unproven cases retain normal execution.
  Direct positional calls with two to four local or literal operands can
  pass registers in evaluation order without argument staging instructions.
  Short integer arguments can share a compact, length-delimited encoding.
  Slot signatures and the first observed cell filter out misses. A match
  still requires the complete key and all remaining observations.
  An immediately tested tuple conversion may use a list's elements during
  the lookup. The result is materialized on any branch where the tuple
  might be read before its next definition. Both instructions remain
  metered and the borrowed key cannot escape the lookup.
  Conditional expressions used only for branching retain short-circuit
  order without materializing intermediate operands. A rotated for-loop
  tests the live iterator at entry and on each back edge. Fixed-size
  parallel assignments can omit a temporary container while retaining
  source bindings through the last RHS evaluation. Integer formatting
  reuses successful conversions by exact format ID and integer value.
  Calls, back edges and register instructions use the same running VM
  counter. An execution error never restarts the script. Register code
  uses small inline integers and a bounded pool for wider i64 values,
  strings, sequences, tables and plain objects. Iteration over a directly consumed generator suspends at
  yield. Imports, files, cancellation and the command result still belong
  to the calling VM.
* Assignments to workspace module attributes update the imported module.
  Built-in modules are read-only. Percent formatting accepts plain s, r and
  integer d, f and e with optional precision, and doubled percent signs.
  base64.b64decode accepts wrapped input by default and rejects non-alphabet
  characters with validate=True. Wire base64 always uses strict decoding.
* jsonschema.validate provides a bounded subset over JSON values. It checks
  object properties, required keys, additional properties, homogeneous
  arrays, scalar types, enum/const, numeric bounds and sizes. Format is an
  annotation without a format checker. Unsupported schema keywords fail
  even in an unused branch. The module reports native-subset.
* duckdb.connect exposes a subset of the Python frame API implemented by
  GraphiteSQL (version marker native-subset-graphitesql). A private memory
  connection keeps frame references with register/unregister. execute
  writes one private, size-limited snapshot using the engine's record and
  b-tree writers. No generated CREATE or INSERT program runs on the Python
  stack. A read-only connection prepares and executes one inspected
  SELECT, including joins, CTEs, aggregates,
  windows, anonymous bindings and ISO DATE literals. df or fetchdf consumes
  the result. The input limit across registered frames is 65,536 cells and
  2 MiB of scalar payload. Dates use ISO text, booleans use integers and
  NaN maps to NULL. SQL affinity, aggregates and unordered output follow
  the linked engine. This does not supply DuckDB storage, external files,
  extensions, arbitrary DuckDB syntax or full dtype compatibility.
* Native CSV, JSON, base64, calendar and frame operators include timestamp
  parsing, normalization, inner joins, filtering, nullable conversions,
  grouping, column mapping and record conversion. read_csv can parse named
  date columns in the supported calendar formats. One invalid entry leaves
  the column unchanged. Frame.head slices rows, Series.nunique drops missing
  entries by default. Single-key groupby supports dropna and sort flags,
  retaining row order inside each group. It supports selecting a column,
  calling apply with a Python function and converting its keyed results
  to a dictionary. Preview formatting covers small scalar tables, without
  terminal-width folding or pandas dtype-specific formatting.
  The flat Parquet reader
  accepts plain and dictionary V1 pages, uncompressed or raw Snappy. The
  writer emits uncompressed V1 columns with an explicit schema.
  ParquetFile exposes schema, schema_arrow and read for flat boolean,
  int32, int64, double and UTF-8 string columns. Schema output includes
  field ids and nullability and omits the CPython object address. Table
  display uses a single chunk and does not expose user metadata. Nested
  schemas, extension dtypes, full pandas indices, arbitrary formats and
  compression selection are unsupported.
* An embedding application can own an Interpreter across complete input
  cells. Names, modules and workspace files persist. Each execute call
  returns only that cell's outputs and changes. Budgets apply across cells.
  Ordinary v1 invocations remain separate processes. With -i, a finite
  stdin transcript continues in the namespace of the startup script or
  -c command. Use -iq to omit the banner. Prompts use stderr, expression
  results use stdout, and an empty physical line ends a compound suite.
  Exceptions are reported without CPython traceback frames. SystemExit
  keeps the distinction between a numeric status and a message when an
  exception is caught, suspended or raised again. A string such as "5"
  is printed to stderr and exits with status 1. An exhausted
  budget or an external cancellation ends the session. The v1 transcript
  owns stdin and provides no live terminal or line editor.
* Coroutines support async def, await as a statement or direct assignment
  or return, asyncio.run, create_task, gather, sleep, Event and Semaphore,
  task cancellation, exception propagation and asynchronous cleanup.
  A gather reports the first child error in completion order, even when
  another child is still cleaning up. Cancelling its waiter requests
  cancellation of pending children. With return_exceptions=True, the group
  waits for all children before propagating that cancellation. Repeated
  awaits observe the same outcome. Cancelling a task again during an
  asynchronous finally block can interrupt that cleanup.
  asyncio.run uses the embedded Python Runner. Repeated Runner.run calls
  share a loop and pending work. Closing it cancels and drains its remaining
  tasks. A pending task belongs to a single loop. There is no support for
  loop factories, debug settings, contextvars or scheduling on a stopped loop.
  Synchronous with calls source-defined __enter__ and __exit__ methods.
  Exception exits supply the type and value but no traceback object.
  The default entry supports cooperative yields with sleep(0). Positive
  waits and time.monotonic need invoke_timed or a session with a Timer
  supplied by the embedding activity. Without it the request fails.
  A deadlocked event loop is reported as an error. get_running_loop
  exposes loop identity, status, create_task and monotonic time.
  signal.raise_signal(SIGINT) inside asyncio.run cancels the main task
  before raising KeyboardInterrupt. A cancelled parent observes a child's
  cleanup error or return value. External interruption exits with 130.
  Workspace output directories must be supplied even when a filename is
  computed inside a cleanup handler.
* invoke_in_process accepts an optional nonzero process ID from the caller.
  Only that ID can be used for os.getpid and os.kill with SIGINT or 0.
  The plain v1 and invoke_timed entries do not supply a PID, so process
  lookup fails explicitly. No cross-process signalling, general signal
  handlers, socket event loops or asynchronous iterators are provided.
* subprocess.run accepts an argument vector (or a single executable name)
  without shell splitting. It supports check, capture_output, text (UTF-8),
  input, PIPE and DEVNULL. CompletedProcess provides args, returncode,
  stdout, stderr and check_returncode(). A checked failure raises
  CalledProcessError with cmd, returncode, output/stdout and stderr.
  A missing executable raises FileNotFoundError independently of check.
  Commands are restricted to the native /bin and /usr/bin entries for
  echo, printf, true, false, pwd, cat (stdin only) and Python/pip.
  The byte utilities support stderr=STDOUT and use the guest activity
  provider when available. The standalone package executes the same
  utilities synchronously. A failed submission is never retried.
  Nested Python uses a separate interpreter and the caller's workspace,
  remaining step budget, deadline and cancellation signal, up to four
  nested invocations. It does not inherit the caller's PID. Shell mode,
  arbitrary executables, general descriptor redirection and per-call
  timeouts are unsupported. No child invocation runs a host command.
* concurrent.futures.ProcessPoolExecutor uses the scoped child activities
  supplied by the guest scheduler. Without that capability, construction
  raises NotImplementedError. A submission starts an independent activity
  with its own identity, cancellation check and interpreter. At capacity,
  submit waits for a slot by collecting an older result. Repeated result()
  calls share the completed value or exception. Shutdown and context exit
  collect outstanding children. Parent interruption stops the whole group.
  This subset uses one activity per call, up to max_workers in flight.
  There is no persistent worker state, timeout argument or Future.cancel().
  A pool freezes one module's bindings at first function submission. Code
  and arguments are transferred as native instructions and values. Only
  top-level synchronous functions and builtins are accepted. Workspace
  files supplied to the command are shared as immutable byte buffers, with
  local copy-on-write. A child file delta is rejected at result retrieval.
  A sparse page source, closures, cross-module pools and direct transfer
  of handles are unsupported.
* Dictionaries and sets keep insertion order and index larger collections
  of strings and tuples of strings by entry offsets. Other keys retain
  element-wise equality. Indexing a string returns one Unicode scalar
  without materializing a list of its characters.
* pip, pip3 and python -m pip install offline distributions. This runtime
  ships its own pandas and numpy subsets (0.1.0+wagent.1) as Python sources
  in src/wheel over the native table and f64 array operators. With no
  explicit archive location, an unpinned or matching request selects the
  local release when there is no matching wheel. pandas requires the exact
  numpy release. Both install in one workspace delta with METADATA, WHEEL
  and SHA-256 RECORD entries. --no-deps skips the dependency and leaves
  the check to import. A malformed selected wheel fails installation.
  Explicit --find-links restricts the search to that directory.
  Imported source takes precedence over the standalone operators. Check
  __file__ and __version__ for installed packages. The standalone operators
  report native-subset. A failed initializer propagates its error.
* For an external archive, supply one offline pure Python wheel.
  Name matching ignores case and treats each run of dots, underscores or
  hyphens as one separator. Supply a .whl path or a name with optional
  exact version, --find-links and --target. Both installation and import
  use `$HOME/.native/site-packages` when HOME is absolute, so changing
  directories preserves access to the installation. Requests without an
  absolute HOME retain the relative `.native/site-packages` site. An explicit
  --target or -t takes precedence over PIP_TARGET, which overrides the install
  destination only. Use PYTHONPATH to import from a custom destination.
  The workspace must supply the selected archive and later expose the
  installed modules. ZIP storage and deflate, checksums and SHA-256
  RECORD entries are checked before writing. No index, executable extension,
  external dependency solver, entry point installation or native package upgrade is
  provided. A binary wheel cannot enable new interpreter modules.
* PIL.Image opens bounded JPEG and non-animated 8-bit grayscale and truecolor
  PNG. The native operators convert modes, access pixels and encode PNG or
  JPEG. The NumPy subset can expose pixel channels, count unique rows, sort
  indices, sum packed boolean masks and compare broadcast integer grids.
  JPEG results can differ after decoding. Axis support is limited and
  argsort uses stable ordering even for ties.
* Sequence sorting accepts tuple and list keys. Iterators, reduce, chain,
  rational arithmetic, compensated floating sums and calendar operations
  cover common in-memory loops. Comprehensions can use
  multiple dependent iterables and filters. Generator expressions bind the outer iterator immediately and
  evaluate filters, nested iterables and results on demand. Functions
  with yield statements also suspend and resume on demand. next, for, explicit close, nested loops and finally handlers
  share the interpreter's continuation stack. Supported deque operations
  include append, appendleft, pop, popleft and clear. The interpreter
  does not implement send, throw, yield from, automatic generator
  finalization or async generators. Fractions use reduced signed 64-bit components.
  Gregorian dates and datetimes use whole seconds. Datetimes support
  naive values and UTC, including ISO 8601 Z and +00:00 suffixes.
  Converting a Unix timestamp requires explicit UTC. datetime.now with
  UTC and time.time require a wall clock through Timer::unix_seconds.
  An embedding that supplies only monotonic time returns NotImplementedError
  for wall time. Local zones and fractional seconds are unsupported.
* UTF-8 regular expressions support captures and lookaround within the
  fancy-regex dialect and limits. Hashing supports SHA-256 and PBKDF2
  with HMAC-SHA-256. Native SQLite uses the
  [shared GraphiteSQL port](../data/graphitesql/README.md) to keep parser
  stack budgets local to each query. It works in memory or on a supplied
  SQLite file. The interpreter binds parameters, tracks independent cursors
  and converts rows to Python tuples on fetchone, fetchmany or fetchall.
  Cursor.description builds DB-API tuples lazily from result labels, including
  for empty results. It survives fetching or closing the cursor. Re-executing
  a statement replaces the description and preserves any earlier tuple held
  by the program. Read-only metadata includes PRAGMA index_list. sqlite3.sqlite_version
  names the SQL engine's SQLite compatibility target, also returned by
  sqlite_version(). Write pragmas remain unavailable.
  Closing or replacing a cursor releases its pending rows. GraphiteSQL still
  materializes the SQL result before checking the 65,536 row and remaining
  arena limits. Very large intermediate results can exhaust the allocator
  first. Cancelling a scan or sort is cooperative.

  A fixed snapshot supplies pages on demand. It must be a checkpointed
  image. Writes are refused even if the supplied mode contains a write bit.
  Ordinary files share their original bytes with the pager until a change.
  Only committed images or autocommitted schema changes become file deltas.
  A connection context commits on normal exit and rolls back on exception.
  A failed workspace publication invalidates the private connection and its
  cursors. An earlier committed revision stays visible. A second connection
  to an ordinary open file in one session is rejected.
* pathlib.Path, os and shutil operate on the supplied file view. Use
  explicit inputs for directory traversal. rglob supports * and simple
  extension patterns. Files and fixed page snapshots accept only rwx
  bits. Directories also accept setgid, which propagates to new directories
  at creation, including install and bytecode directories. A command can
  change a new directory's rwx bits while preserving setgid. Changing
  setgid itself cannot be represented by the creation delta and fails
  explicitly.
  The package can create and remove directories, set
  permissions on new directories and writable files, read and write UTF-8
  or bytes and remove trees in child-first order. Recreating a removed
  directory in one request retains its original mode. A different mode or
  a cross-type replacement cannot be published in one delta and fails
  explicitly. There are no symlinks
  or open-file unlinks. Dynamic paths outside the supplied view are absent.
* JSON loads preserves insertion order, replaces duplicate values in place
  and parses raw numbers independently of Cargo feature unification.
  File iteration, defaultdict and decimal operations are available. The decimal subset accepts integers
  and strings, uses up to 28 digits and a scale from -28 to 56, and
  supports quantize with half-even or half-up rounding. Out-of-range
  calculations fail. Signed decimal zero and context settings are absent.
* Unsupported packages and unsupported install options give errors.
  This package does not yet provide the full standard library, full data libraries
  or a CPython-compatible terminal console.

The interpreter is an original implementation. Dependencies
include fancy-regex (MIT), graphitesql (blessing), hmac (MIT or
Apache-2.0), libm (MIT), base64 (MIT or Apache-2.0), serde and serde_json
(MIT or Apache-2.0). Wheel and image handling use crc32fast and sha2
(MIT or Apache-2.0), miniz_oxide and Zune decoders (MIT, Apache-2.0 or
Zlib), and jpeg-encoder ((MIT or Apache-2.0) and IJG). This software is
based in part on the work of the Independent JPEG Group. All of these
libraries are built without std. The differential tests use external
Python packages only as references and to generate input data.

## Untimed language observations

A trusted diagnostic caller can use `Command::invoke_with_audit` after
command selection or `invoke_native_with_audit` on a native request.
Both take the usual request and context plus
`&mut dyn FnMut(&[u8]) -> bool`. The callback receives one private UTF-8
JSON record including its final LF. It must return true only on complete
delivery. No environment variable or script enables this channel. Keep
the stream separate from stdout, stderr, files, grading and timing.
It contains program metadata and typed values. Bind the command, PID,
activity, input files, executable digest and collector before running.
A PID can recur in a different job. The process alone cannot attest its
own binary or correlate a later tool delivery.

* Each record is `[sequence,[line,column],parent,kind,data]`. Sequence
  starts at one. Locations use physical lines from one and UTF-8 byte
  columns from zero. `[0,0]` is the command boundary. Parent is the
  active call sequence or zero. A call snapshots the target (including a
  bound receiver), positional values and named values before dispatch.
  `return` and `raise` close that exact call. Argument evaluation in Python
  precedes entry. A nested function can enter a different source unit.
* `begin` includes format 1, PID, cwd digest, stdin size and digest.
  `source` identifies the actual code, stdin, console cell, file or
  bundled module, its optional path digest, byte count and digest.
  `unit` selects that record by sequence. `initialize` ties source module
  execution to its name, source and path. `module` records the resolved
  origin, error and available native release. `attr` and `index` record
  input, name or subscript and outcome. `slice` preserves omitted parts
  before evaluation defaults the step to one.
* Values carry tags. Integers and booleans are literal. A float carries
  its exact bits. Text, bytes and paths carry byte count and SHA-256.
  Containers include their allocation generation and ordered content.
  Generation numbers are unique within the invocation, even after arena
  reuse. Image values include mode, dimensions and pixel digest. Arrays
  include dtype, logical shape, encoding and SHA-256. Integer and float
  arrays use little-endian C order. An unpacked boolean consumes one byte.
  A lazy outer sum carries two axis digests instead of a materialized result.
  A NumPy scalar has a scalar tag, dtype, empty shape and a digest of
  its little-endian payload. Python numbers have distinct tags. The ogrid
  receiver has the OGridClass tag. Omitted slice steps remain null in the
  index arguments, including when the generated range uses a unit stride.
  An exception records class and message digest.
* `create`, `insert`, `bind` and `materialize` identify sets, individual
  insertions (including duplicates), aliases by symbol digest and snapshots.
  `iter` identifies the actual source, `yield` refers to that iterator
  sequence, and `body` records completion of a for body. A break need not
  exhaust an iterator. `exhaust` and `iter_error` are distinct.
  `in` and `not in` identify the tested operand, container and decision.
  Each entry of `branches` has its own line, column, operation and outcome.
  A `suite` decision is the compiler-generated guard around an if group.
  Each `if` decision uses the actual if or elif location.
  `append` ties the mutated list generation and slot to the inserted value.
  A returned list can be matched to its next traversal and consumed slots.
* Stream events give byte offset, length and SHA-256. Final response
  effects are `write`, `mkdir` and `remove`. Workspace commits, staged files
  and subsequent delivery require the outer workspace and dispatch log.
  `end` gives status, remaining VM steps (null before startup) and both
  output digests. The final record is
  `["seal",count,bytes,sha256,loss]` over all earlier bytes including LFs.
  Only a null loss, continuous nesting, matching identity, complete end,
  exact lengths and valid independent digests permit further checks.
  A missing seal, unsupported value or execution mode (including register
  code and bytecode), unresolvable site, failed callback or capacity loss
  invalidates evidence even if the program succeeded. Limits include
  65,536 events, 128 KiB per record and 8 MiB per invocation.

Run `cargo test --release --locked -p wagent-native-language --lib vm::observe`.
For private single-source captures, `tests/audit_flow.py` checks framing
and independent output bytes and follows literal-set visits through list
production, return, consumption and output. It deliberately rejects flows
outside that proof. Separately compare member multisets, decisions, API
events, downstream effects and delivered bytes to a frozen control.

## Independent validation

The isolated probe in tests/native-tools can load this package by path
without changing the root workspace. Use a fresh private output directory.
With the pinned toolchain and reference NumPy installed, run from the repo root

```sh
python3 -B tests/native-tools/probe.py --package language --out "$OUT" --build-only
TMPDIR="$OUT/tmp" PYTHONPATH=tests/native-tools python3 -B tools/native/language/tests/differential.py "$OUT/probe.elf"
```

Each probe boots a fresh single-CPU QEMU guest under the shared lease. It
compares actual output, status and workspace deltas. Failure cases compare
the exception class, not a complete CPython traceback. These checks exercise
the package ABI independently of the shell and worker.

For table cases run tests/tables.py from this package using the same command
line and a reference environment with pandas and PyArrow as well as NumPy.
Use tests/async_cases.py for cooperative cancellation and scheduling.
Run tests/interrupts.py for direct task and gather cancellation, loop
lifetime and interrupt delivery.
The table test reads output with an independent Parquet reader. It compares values,
field order, types and nullability. Encodings need not be byte-identical.


Use tests/wheels.py for offline install and import checks with pip. Use
tests/pictures.py with Pillow and NumPy for pixel and grid checks. JPEG
comparisons check dimensions and quantization tables and report decoded
mean absolute error per channel.

Run tests/paths.py as an unprivileged user for creation, removal,
read denial, file modes, JSON lines and decimal rounding. Run tests/stdlib.py for SQLite file integrity, read-only handling, hash
and pattern differentials. Use tests/database.py for interleaved cursors,
transaction exceptions and independent integrity checks of the resulting
images. Run tests/more.py for fractions, sorting, powers,
dates, iterators and CSV. Use Python 3.12 for the reference interpreter.

For the full worker scenario, provide an agent-probe-kernel with acceptance,
diagnostics and model-harness/native-tools. On a KVM test machine with the
shared VM toolchain, run the following from the repository root. Supply
a new private output path outside the source tree. The wrapper takes an
exclusive VM lease. Three independent workers use generated inputs and no
tool volume. The worker test covers real pipes, files, permissions, array
operations, a positive asynchronous wait, regular expressions, binary fields,
least squares, separate SQLite connections, self-interruption, a background child
receiving SIGINT, interactive prompts, class comparisons,
loop reuse, method inspection and exit codes. The worker discards pending
deltas on activity interruption, including finalizer writes. Cancelling tasks
inside a successful Python invocation allows the worker to publish those
writes. The package tests independently check the private finalizer results
before worker publication.

```sh
python3 -B tools/native/language/tests/worker.py "$KERNEL" "$OUT"
```
Run tests/pressure.py with NumPy to check repeated regular expressions,
tuple membership and long numeric vectors in a guest whose heap does
not recycle memory within the request.

Use tests/binary.py to compare integer-seeded random streams, explicit
standard-size byte order, numeric fields, padding and file bytes against
CPython. The non-cryptographic random generator requires an integer seed.
Native struct layouts, pointer fields and values outside signed 64-bit
integers are unsupported.

Use tests/linear.py with NumPy for least squares, norm selection, singular
errors and binary and text array files.

Use tests/imports.py for package entry points, nested relative imports,
comprehensions and missing exports.

The inspect subset supports signature display for source functions with
ordinary parameters, common type expressions, postponed annotations and
definition-time defaults. It exposes isfunction and iscoroutinefunction.
getsource reads the definition span of an interpreted function or method
from its parsed file, including the Python runner that dispatches SIGINT.
It cannot recover the source of Rust operators, interactive cells or lambdas.
The native implementation has its own source text. It does not implement
the entire Signature API. Use tests/signature.py and tests/runners.py for
CPython comparisons.

Run tests/iteration.py to compare partial consumption, generator cleanup,
exceptions and deque traversal.

Use tests/formatting.py for module attribute updates, percent formatting,
lazy short-circuiting, arithmetic evaluation order and base64 validation.

Use tests/calendar_cases.py to compare date arithmetic, UTC timestamps,
nested dictionary equality and errors. Run cargo test -p wagent-native-language
--features serde_json/arbitrary_precision to exercise number decoding under
the same dependency features as the full kernel.

Use tests/classes.py for module-defined classes, heap ties, interrupted
comparisons, iteration and dictionary keys.

Run tests/console.py for prompt streams, continuation lines, expressions,
script state, errors, writes and exit status in interactive mode.

### Native set iteration

Both execution engines traverse occupied set slots. Dictionaries retain
insertion order. For 64-bit CPython 3.12 numeric and immutable tuple keys,
the set index follows numeric hashing, tuple mixing, bounded linear probes,
perturbation and growth in slot order. Constant displays with at least
three members go through the frozen constant layout before the mutable
set merge. Computed displays, comprehensions and iterable constructors
insert at runtime. Deletion leaves a probe marker. A set iterator observes
size changes and reports them before yielding another member.

Set order is not a Python language guarantee. Text and byte strings use a
local content hash, so their order need not match a salted host interpreter.
The subset does not emulate arbitrary user-defined hash/equality callbacks,
NaN identity, or compiler-wide pooling across separate constant displays.
The source observer records source inserts separately from the physical
snapshot and each subsequent visit. The independent literal review checks
both sequences against the parsed operands and CPython constant layout.
