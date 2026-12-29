# Native commands

This crate uses Rust with no_std and alloc. It never starts an ELF binary or
delegates work to a host. The computation here is native Rust, separate from
the program stream interfaces.

* Package entry point `invoke(&[u8]) -> Option<Vec<u8>>` returns None only
  for an unowned command. The final dispatcher `dispatch(&[u8]) -> Vec<u8>`
  reports status 127 for an unknown command.
* In-process callers use `invoke_native(NativeRequest, protocol::Context)`
  for the same ownership boundary or `dispatch_native` for final dispatch.
  Both consume sparse byte inputs and return owned byte deltas. `owns`
  reports whether a command belongs to core. The optional activity clock,
  process identity, cancellation callback and one immutable file revision
  are outside the JSON schema. A revision cannot shadow a supplied path.
  Reads check its mode, writes and removals are rejected. The byte adapter
  retains the 1 MiB command and 2 MiB wire limits. Both the sparse view
  and the live native workspace count up to 16 MiB of logical files,
  subject to any smaller grant. A move, removal or replacement releases
  the displaced file's charge. Standard streams have a separate budget.
* A UTF-8 JSON request contains v (1), argv (including command name), cwd
  (absolute), env (string map), stdin_b64, files (absolute paths mapped to
  mode and data_b64), and dirs (absolute paths mapped to integer modes).
  Base64 uses the padded standard alphabet. The caller supplies just the
  required inputs. Missing parents in a sparse request have mode 0755.
* A response contains v (1), status, stdout_b64, stderr_b64, writes (same
  shape as files), mkdirs (same shape as dirs) and removes (absolute paths).
  Writes include mode changes. Consumers must check status even with deltas.
* The kernel-facing API is `Session::run`. Keep one session per isolated
  worker and pass a Workspace implementing point lookups and scoped updates.
  Command names, arguments, input and results have bounded sizes. Workspaces
  signal cancellation through cancelled(). The wire adapter holds no global
  session or file state.
  Workspaces may consume a producer buffer via `write_owned` or
  `append_owned`. Borrowed adapters remain supported. On native-only workers
  the assignment root inherits the workspace byte quota for local files.
  The shell moves a single output buffer through plain cat, pipe consumers
  and file redirects. Combining fragments, transforming bytes or handing
  a borrowed input to an owning package may still allocate a new buffer.
  An empty redirect can grow beyond the initial page. More specific quota
  declarations take precedence. The command size and output limits still apply.

Run `cargo test --locked -p wagent-native-core` for working examples. The
shell subset is under development. Recursive script entry, pipelines, basic
redirection, status tests and permission changes use the same command API.
Workspace file operations and script lookup check each directory before
processing the next path component, including `.` and `..`. A trailing slash
requires a directory. A failed file lookup makes a shell file test false.
`mkdir -p` creates intermediate directories in traversal order and grants
their owner write and search permission even under a restrictive umask.
The shell splits unquoted expansions on spaces, tabs and newlines by default.
An ASCII `IFS` up to 1,024 bytes can disable splitting or introduce explicit
delimiters. A new shell resets inherited separators. Quoted wildcards remain
literal even when adjacent to an active `*` or `?` in any path component.
Expansion checks search permission at each directory and read permission
before listing it. A trailing slash selects directories. An unmatched word
keeps its literal spelling. One expansion examines up to 4,096 entries and
returns at most 1,024 paths within the command size limit.
The shell keeps quoted empty arguments and passes positional parameters through script files
and `sh -c`. Use `set --` and `shift` to change them. Both `$(...)` and backtick substitutions
preserve diagnostics and supply the status for an assignment. A child shell
has its own directory and variables. Sourced scripts share the caller's
state. Child interpreters and packages receive exported variables and
temporary assignment prefixes. Plain shell variables remain local. Use
`export NAME`, `export NAME=value`, `export -n NAME` or `unset NAME` to
control inheritance. The sh and bash entries accept grouped -a, -e, -u,
-o pipefail, -c and -s flags. Flag effects are scoped to that invocation.
An if/elif/else or for statement can be tested as a unit in an AND/OR
list. A skipped condition does not execute any arm. Pipeline negation uses
the final status after pipefail. The saved cursor retains the active arm when
an OS timer suspends the shell. While and until loops test the condition
on each iteration and share the command and nesting limits with for loops.
Loops and if statements can receive and produce pipes. Each pipeline
stage runs with a private copy of the shell state. A redirect after done
or fi opens once for the whole block. A skipped pipeline leaves every file
untouched, including redirects inside a nested loop.
A finite input has one read position across successive reads, sourced
scripts, command substitutions and plain cat. A substitution inherits
the caller's input position and keeps its own captured stdout. Redirects
inside it give the child a separate input. A labelled terminal publishes
earlier top-level output before a substitution can wait for input.
The shell expands command arguments before opening redirects in source
order. Package discovery borrows unread bytes. Only after authorization and
the cancellation check can a consumer take the buffer. Named-only filters,
pip, Python version and option errors, editors, proof tools and compilers
leave it in place. A make recipe or Python script can read stdin. These
calls still take the buffer because v1 cannot report partial consumption. Multi-byte separators, bracket expressions
and general job control
are outside this subset.

## Guest entry

Build a separate guest with `cargo build --locked -j6 --release -p agent-kernel
-p model-harness --features model-harness/native-tools --target x86_64-unknown-none`.
Use that image with `python3 -m q1.bundle_gateway --native-tools` and the
ordinary bundle, checker volume, budget, cache and output arguments. The
gateway feeds native commands the original shell text and attaches no
Linux toolbox to this guest. Stream steps continue to use `work.run_file`.
The default build and replay path keep the existing launcher.

The native-tools feature also selects guarded 128 KiB scheduler stacks
for this image. A shell can enter the interpreter and the SQL parser in
the same turn. All carriers share one pool, so in a release image each
allocated slot costs 64 KiB more, including idle slots until reclamation.
The pool still obtains memory in 2 MiB extents when available. Boot and
privilege stacks, guest RAM, command limits and deadlines are unchanged.
The worker keeps the compiled script boxed across waits and returns from
file discovery before entering a package. A guard page detects overflow,
but cannot recover an arbitrary fault in Rust library code.

The shell supports read-only integer expansion with `$((expression))`.
It accepts decimal, octal and hexadecimal integers, numeric shell and
positional parameters, parentheses, unary signs, arithmetic, bitwise,
comparison and short-circuit logical operators. Signed operations wrap
at 64 bits. The parser limits the source to 4096 bytes, 512 operands
and 20 nesting levels. Assignment, exponentiation, increment, recursive
evaluation of variable contents and command substitution inside arithmetic
are unsupported.

`stat -c FORMAT` reads mode, length and type through workspace metadata.
It accepts `%a`, `%s`, `%n`, `%F` and `%%`. The native `busybox` entry
provides the grep, awk and stat applets using their linked implementations.
The applet name is resolved independently of PATH. Other applets fail
explicitly.

For a diagnostic capture, add `--serial-tool-audit` to either arm of
`q1.bundle_gateway`. Each observed lane records ordered calls and returns
under `mechanisms.tool_audit.inputs`. Check `serial_complete` before using
the event sequence. A rejected operation has no executed guest command.
Use `--full-tool-results` separately for comparing returned pages. An
incomplete stream or a truncated page cannot establish byte equality.
These options preserve the registered deadlines and the original checker.

The worker parses each command as a Bash stdin group. The opening brace
occupies line one. The native frontend uses `/bin/bash` for `$0` and launch
diagnostics. Words carry source lines across multiline quotes, here-documents
and suspended activities. Explicit exit propagates through loops and sourced
files. Each pipeline stage and subshell keeps its own exit state.

`native_run(command, cwd, session, wait_ms, lifetime_ms)` requires a private
assignment. Use `once` for an independent shell or `start`, `resume`, `end`
on one worker activity for a stateful sequence. Reads pin a revision and
use its committed length. Binary writes share the file service and its
permission, copy-on-write and quota checks. A worker activity executes the
command. An independent timer releases the foreground waiter. A zero wait
returns a ticket immediately. The same caller can use shell_output to poll
or wait for the final bytes, or shell_cancel to request interruption.
Cancellation and lifetime checks are cooperative between commands and at
file operations. A suspension publishes the bytes produced so far. The
output version advances once per nonempty publication and once when
the job ends. Reads use byte offsets across revisions. The guest joins
stdout and stderr at command boundaries. Package v1 keeps separate streams,
so interleaving inside one package call is unavailable. A missing package
or unsupported syntax is an error. The shell does not execute machine code
or consult the host.

For a labelled job use `open:N`, where N is a positive integer local to the
calling activity. Use an empty command with `poll:N` to wait for another
foreground interval or `join:N` to wait until completion. Use a single Ctrl-C
byte with `interrupt:N`. Use `send:N` with UTF-8 text to supply input and
`eof:N` with an empty string to close the input side. These return the next
page with the same foreground wait rules as a poll. A top-level `read [-r]
[name ...]` consumes a logical line and assigns its fields using ASCII IFS.
Without -r a backslash quotes a separator or joins two physical lines.
Plain `cat` streams lines until EOF. Input may arrive
in fragments, with a 1 MiB cumulative bound per job. EOF also releases a
partial line. No terminal driver, echo or job-control signals are implied.
Pipelines, here-strings and file redirections use their own input.
The original job retains its activity, lifetime and
output cursor. A live interrupt reports cancelled and exit code 130. A job
that has already exited reports its actual terminal state. No operation
starts a replacement process. Run `node tools/native/core/tests/terminal.mjs PATH`
under the same exclusive guest lease as the worker challenge below.

Read `next_offset` even on completed jobs. A completed page can have
`truncated: true`. The first page carries up to 4 KiB of bytes. Further
pages can carry up to 32 KiB, but use the 4 KiB bound when UTF-8 is
invalid or JSON escaping would exceed 44 KiB of payload in the 64 KiB
worker window. The window is shared with prompts and other results.
Reassemble from `bytes` when present and UTF-8 encoded `text` otherwise.
The output version and exit code of a finished job stay fixed while
reading its remaining pages.

In a toolbox-free guest the assignment owns a private `/tmp` directory
used for HOME and TMPDIR. New temporary roots have mode 0700. Files can
grow under the same local directory quota policy as the workspace.
An attached entry retains its mode, contents and existing creation quota.
An independent `file_write` in this private native view uses the initial
022 mask when creating a file. Replacing contents preserves permissions.
Shell redirects pass the current shell's mask at creation time.
The shell opens output redirections before executing their producer. For
`>>`, the file service checks the size limit at logical EOF and appends
under the file lock. Append requires write permission only and transfers
just the new bytes.
`printf` writes bytes, including NUL and non-UTF-8 octets, through the same
pipeline and file interface. It supports `%%`, `%s`, `%c`, `%b`, integer
conversions `diouxX`, and octal, hex, Unicode and control escapes. The
`%b` and `echo -e` escape grammar accepts `\0nnn` and stops output at `\c`.
Field widths, precision and floating-point formatting are unsupported.
The OS shell starts with PATH=/usr/bin:/bin and LANG=en_US.UTF-8.
For ASCII names, `tree` and `ls` compare base letters and digits before
case and punctuation in this locale. LC_ALL and LC_COLLATE take priority.
C and C.UTF-8 use byte order. Full Unicode locale collation is unavailable.
The native `find` parses grouped expressions up to depth 12, short-circuits
AND and OR, and evaluates `-print` and `-print0` where they occur. Predicates
cover name, path, file or directory type, size, and exact, all-bit or any-bit
octal permission tests. Minimum and maximum depth apply to the whole walk.
Native inspection and transfer
commands (file, write_file, view_image) live under /native/bin. The standalone
wire session includes this directory in its default PATH. Explicit paths and
command discovery use the same installation directories.
The `file` command recognizes empty files, ASCII, Bash scripts with a
`#!/bin/bash` first line, and PNG headers. It checks the IHDR checksum,
dimensions, bit depth, color type and interlace method. This identifies the
format without decoding pixels. Use `view_image` to validate the image.
Other binary data is reported as `data`.

Top-level shell jobs use `Script::advance`. Sleep suspends the activity on
the OS timer, saving the instruction position, branches, output and remaining
command budget. The synchronous v1 entry point rejects a positive sleep when
no scheduler is present. Nested scripts, loops and pipeline stages park their
current activity until a single absolute guest deadline. An interruption or
job expiry stops the wait. Waiting for a child uses completion notifications
and the job deadline. Closing the group signals child pagers as well.
In a guest, a background command gets its own activity, a copy of the
shell state and access to the same private workspace. `$!`, `jobs`, `ps`,
`kill` and `wait` are scoped to that command group. There are at most 16
outstanding children and 1024 starts per invocation. Children cannot spawn
more children. Wait collects output and status, and leaving the group
signals remaining children. Python timer waits use the same guest clock
and observe cancellation. The worker supplies `Workspace::process_id`
to Python for `os.getpid()` and self-directed signals. The foreground
interpreter runs on the shell leader (PID 1). A background interpreter
sees its own child ID, the same number reported by `$!`.

Foreground packages can submit an owned, sendable task through
`Context::submit_child`. The guest creates a separate monitor activity
in the same bounded process group. The task receives a new PID, a clock
and a stop predicate tied to the job deadline. It cannot submit another
task. A package claim cannot collect or cancel shell jobs. A completed
task publishes its private response before the waiter releases the slot.
Dropping a claim cancels and reaps it. The package remains responsible for
merging any returned effects into its own authorized response. The observer
records a task entry only on callback invocation and a wait on actual reap.
A context without a scheduler returns `Unavailable`.

Wire requests
cannot supply a PID. A Python process can probe or interrupt itself but
cannot access another process by guessing an ID.

The trailing `&` starts the whole pipeline or AND/OR list in one child.
Expansion, directory changes, conditionals and redirections run there.
Without job control an asynchronous shell list ignores a targeted SIGINT.
TERM, job cancellation, session closure and the absolute deadline still
stop the child. Direct single-command handles retain their signal API,
including explicit INT, which differs from non-interactive Bash. Nested
background work is rejected. The parent collects child output on wait.

An ordinary top-level `wait` can release the executor stack. The shell
saves the expanded arguments and opened redirects in the cursor. Child
completion wakes the matching PID waiter, or the waiter for all children
after the last one finishes. The worker rechecks readiness after arming
the original deadline to catch a simultaneous completion. A nested,
negated or piped wait still uses the synchronous path.

An interrupt wakes the waiter and sleeping children. When the interrupted
shell returns, the parent keeps its result and parks until each child has
returned and reported its status, subject to the original job deadline.
Resuming this cleanup never re-enters the shell or republishes its output.
Once a child has returned, a later signal cannot change its exit status.

With native tools enabled the v1 file I/O
descriptor of `work.run_file` accepts an optional `shell` array of pairs
`[variable, absolute_output_path]`. Each name and path must be unique,
and each path must be in `outputs`. The next shell turn reads and removes
the published file in the private view. It verifies the source revision,
accepts at most 1 MiB across inputs and trims trailing newlines, preserving
the remaining UTF-8 data literally. No prologue is added to the command.

The image viewer reads one named file, validates and decodes PNG or JPEG
pixels, and returns the original bytes. Use `view_image --metadata -- path`
for format, dimensions and SHA-256. Limits are 1 MiB of input, 4096 pixels
per dimension and 8 MiB of decoded pixels.

The private-worker challenge uses the scenario kernel, which includes
`m4-demo`. Build it with `python3 -B tests/guest-probes/build.py --features
model-harness/native-tools` and pass the printed ELF path to
`python3 -B tests/native-tools/worker.py --kernel PATH --out SCRATCH` on
the test machine. Production gateway runs use the regular kernel above.

The dispatcher links the [language package](../language/README.md) for
python, python3, pip and pip3. All three linked packages consume owned
byte buffers directly. JSON and padded base64 belong to the external v1
transport. The interpreter gets an activity cancellation
predicate, stdin, argument files and exact input candidates from literal
file operations and module names. The worker checks search, owner permissions
and byte limits, then validates deltas against the current workspace. It does
not scan the directory tree. Literal import hints follow regular packages,
relative modules and package entry points in the interpreter's search order,
including grouped flags and attached code or module names. The worker
uses the same parsed command for input discovery and execution. Search
is limited to 18 roots including the script directory and optional site
directory. A regular package restricts descendant lookup to its own root.
File discovery returns before VM execution so a nested query does not
retain temporary dependency sets and parser frames on the activity stack.
With `-i` the startup input and
finite console transcript share the same sparse view and lookup limits.
A cyclic import loads each source into the adapter
once. The limits are 128 sources, 4096 module path probes and 256 hints.
Literal `Path` roots and slash joins can use up to 128 named paths and
32 components per expression. Each file lookup still uses the worker's
view. The UTC clock reads the same epoch as file timestamps and `date`.
Dynamic imports and other computed input paths may still fail. The Python implementation
is a subset. The interpreter and worker share one argument parser and wheel
selection policy. By default the worker installs and finds packages in
`$HOME/.native/site-packages` under the assignment's private home. A change of
working directory leaves that site in place. Requests without an absolute HOME
retain the relative site. Explicit pip targets are ordinary workspace paths.
The installer checks destination ancestors and occupied entries against the live
workspace before emitting any changes. There is no network package fetch or binary
extension loader. Ordinary reads retain the 1 MiB limit. The Python input
window and each inline file in a package delta are bounded at 2 MiB.
The 16 MiB aggregate includes staged and resident files. An authorized
producer can evict closed files through the [protocol](../protocol/README.md)
and reopen them privately. Publication of a staged set requires new files
in existing directories. Larger mixed edits cannot use sequential writes.
Explicit `rglob("*")` and `rglob("*.ext")` can stage a bounded subtree
rooted at a literal path or a literal path variable. Suffix filters exclude
nonmatching file payloads. Directory tests and removals use the path the
interpreter actually evaluated. The shell lends the invocation a read-only
metadata view, subject to the walk and path budgets and cancellation. A
recursive removal enumerates each selected directory, including dotfiles,
without requesting file contents. The interpreter merges those names with
its local edits, checks parent permissions and returns children before their
parents. Recreating a removed directory in one invocation requires the same
effective mode. The workspace validates and applies the delta (at most 1024
paths). The standalone protocol still sees only the supplied entries.

The [build package](../build/README.md) owns coqc and coqchk for the
documented natural number fragment and recheckable native proof objects.
The shell asks the build package for dependencies of make, gfortran,
Coq and Vim until the input set stops growing, limited to 16 dependency
rounds and 1024 paths. Only the package interprets the arguments. For
example, an editor's startup option value is not an input file. The initial
buffer, startup scripts, selected verbose log and existing proof output
are subject to workspace permissions. Editor paths are literal, including
wildcard characters. HOME and TMPDIR supply directory metadata only.
Build commands use the protocol's owned byte request and response. The parser
borrows the same sparse request on each pass. Execution consumes it once and
receives a cancellation callback scoped to the current activity. The public
wire format is unchanged.
After checking execute permission, a linked native Fortran program is passed
to the build package's checked interpreter. ELF files are rejected.
The [data package](../data/README.md) provides filters, search, edits, jq,
CSV utilities, base64, gzip, AWK, SQLite and SPARQL.
Each package owns its commands once. No fallback interpreter is invoked.
The dispatcher transfers raw sparse buffers to the data package. SQL,
single-revision filters and ordinary data invocations receive the worker's
cancellation signal. The complete returned delta is checked before writing,
including a final cancellation check after all destination lookups.
It distinguishes expressions, values and option arguments from paths, including
attached pattern or script files. A literal pattern never authorizes a file read.

The data package selects a page filter or direct inflation from the same
`Prepared` used for ordinary invocation. Core checks the granted operand,
open destination and quota. A failed page read aborts the result. When a
revision reader is available, single-file `wc -c` uses the authorized
logical size. `wc -l`, `-w`, `-L` and simple single-file grep searches read
32 KiB chunks from that revision. Early matches for grep with `-m` or `-q`
stop further reads. The output and individual record limits remain 1 MiB.
File labels, pattern files, multiple inputs and other counting flags use
the bounded sparse adapter.

For a single input, `gzip -d`, `gunzip` and `zcat` can inflate straight
into a private stdout overwrite redirect. Named inputs require stdout
mode. The shell opens the destination before execution, including
permission and umask checks. With a local file policy, the worker accepts
up to 1 MiB compressed input and the smaller of 8 MiB and the declared
quota for decoded output. It checks cancellation and all member checksums
before transferring one owned buffer to the file service. A corrupt or
over-limit stream leaves the opened destination empty. Terminal output,
intermediate pipes, append, shared descriptors and v1 deltas keep their
ordinary bounds.

For SQLite the optional `Workspace::snapshot` returns a reference-counted
`Pages` reader of a single authorized file revision. The guest keeps the
file region pinned for the command, checks cancellation and the logical
length on each page, and transmits no database bytes through JSON. The
shell uses this read-only path for `-readonly`, files without owner write
permission and files over 1 MiB. It resolves nested `.read` scripts within
the workspace. Smaller writable databases use the data package's in-memory
adapter. Independent invocations have private connections and per-parse
stack budgets. Python sqlite3 can read one pinned revision for a literal
connect path to a large or read-only file. Other large files stay subject to
the normal file limit. A pinned connection cannot commit changes. The SQL
VM also checks for cancellation while computing between page reads.

Data commands use the package's borrowed argument plan for both staging
and invocation. The plan looks at the unread suffix of stdin before a
consumer takes it. SQLite with a positional command leaves stdin for the
next reader. Nested `.read` paths use the SQL parser, including its quoting
rules. Inactive text, the database image and unused stdin supply no paths.
Single-file streaming filters still use the revision reader.

For `python3 -m py_compile` the interpreter identifies the source operands
(including names on stdin), the corresponding cache directories and the
specific cache files. The adapter checks existing modes without walking
the rest of the directory. The native VM can load a verified
`.wagent-1.pyc` without its source. Python source discovery does not scan
binary instructions. CPython bytecode is not interchangeable with this format.

## Optional dispatch log

An audited workspace can lend a job its own `DispatchLog`. The log keeps
the shell's call stack across yields and binds the root to the SHA-256 of
the original command. Enter and return records identify the parent call,
resolved package, tool and exit status. They omit argument vectors, input,
environment and file contents. The root counts towards the 256-call limit.
Commands entering the shell dispatcher also carry `argc` and `argv_sha256`.
The latter hashes the bytes of `native-argv-v1` followed by one NUL, then
each expanded word as its little-endian u64 byte count and its UTF-8 bytes.
The digest includes argv[0]. Roots, process controls and make recipe
callbacks have independent identities and no synthetic arguments.

A failed launcher records the shell's lookup decision in `resolution`.
Missing entries use `not-found`, permission and directory failures use
`not-executable`, and rejected file contents use `binary` or `interpreter`.
Unknown names are redacted as `lookup`. A known core command outside PATH
can retain its catalog name. A failed search retains a non-executable
only if no later directory supplies an executable.
Missing returns and statuses 126 and 127 receive no implementation credit.
A suspended wait or sleep retains a single open call until wakeup or
cancellation. Expansion, opening redirects and charging the command budget
happen once, before suspension. The log marks overflow and unfinished
stacks incomplete. Each of the first 16 spawned children has its own
stack bound by job ticket and child PID. Starting a child leaves tracing
of later foreground commands active. If the deadline expires or the
owner closes the group before a child returns, that return is marked `detached` and
incomplete. Closing a suspended child may leave no return to record.
The worker publishes its
result and cancels the alarm before serializing the log. Auditing is opt-in
and does not extend deadlines or grant filesystem access.

For native make, selected recipe commands are nested under the actual
make call. A bounded callback collects their tool names and statuses after
variable expansion and before make handles an ignored error. Dry runs and
rules outside the requested dependency graph generate no child calls.

An ordinary background sleep yields the child script, buffered output
and optional dispatch stack to the scheduler until the earlier of its
timer and the job deadline. A signal wakes the selected timer. Closing
the group wakes every remaining child and discards its continuation.
Nested commands that cannot suspend the script still use the carrier
event and recheck the stop condition on wakeup.

### Directory timestamps in an untimed audit

For a predeclared, single-lane development capture with the ordinary
native-tools image, add `--untimed-directory-times` to the isolated
`q1.bundle_gateway --native-tools --native-isolation --collect-only`
invocation. Keep it off for timing. This sets the trusted boot key
`GATEWAY_DIRECTORY_TIMES=1` inside the existing gateway trace and tool
audit. Shell variables cannot enable it. Only foreground `once` jobs can
produce this field. The full observation image uses its existing recorder.

For successful long directory listings, read `directory_times` beside
`events` in the serial `native-dispatch` record or in
`mechanisms.tool_audit.native_dispatch.jobs[]`. Require version `v=1`,
`complete=true` and a unique binding to the original launch, view,
activity, command digest, coordinate, dispatch and complete response
pages. The output digest applies to the individual `ls` stdout before
shell composition. A redirect, transformation or ambiguous placement
needs separate evidence. No time value is inferred from displayed text.

The lookup key is the environment (`view_sha256`, over the displayed
environment ID) and effective path (`path_sha256`). The source
`file_times.path` identifies the existing environment path lookup.
The display clock `file_time_origin+monotonic` uses the boot UTC anchor
plus elapsed monotonic time. Each member of `listings` records the
dispatch `call`, clock `now`, stdout `bytes` and `sha256`, and ordered
directory `entries`. Each entry gives `parent_sha256` over the directory
being enumerated (null for a direct operand), `name_sha256` over the
display name, effective path digest, `mode`, `modified`, `format`, and
the zero-based byte `offset` and `length` of the formatted time. All
string digests use unmodified UTF-8 and lower-case SHA-256 hex.

Recompute the bytes independently in UTC from integer Unix seconds.
Use English month abbreviations, a space-padded day and `%b %e %H:%M`
when `now - 183 * 86400 < modified <= now + 3600`. Otherwise use
`%b %e  %Y`. Verify the actual span and all surrounding bytes. A missing
receipt, absent clock, truncated trace or overflow beyond 32 directory
entries per job cannot substantiate a difference. Keep the raw bytes
and verdict. This evidence alone establishes neither the history of a
different environment nor the use of a result by subsequent operations.

### Untimed workspace observations

Build the harness with `model-harness/native-observation` and install a
trusted dispatch observer. The private serial record gains an
`observation` object (v1). Keep the original line, activity, command
digest and dispatch tree together. Each event has a zero-based `seq`,
a dispatch `call`, a `kind` and `data`. Shell work outside a command,
including opening a redirection, belongs to its enclosing call.
No observation is returned in a tool's output.

`native_run` in `once` mode uses `Script::bash_group`. Its virtual opener
advances the parser's first line without prepending any bytes. In this
diagnostic build only, a trusted observer can also request `plain`
for an independent `Script::new` run with the same shell name.
`parse` binds the entry, first line, offset, length and SHA-256 of the
input. Use `invoke` and `diagnostic` to locate the command word by byte
offset, physical line and logical line in that source. Nested shell
sources end at `leave-source`. Failure before the root parse leaves
the observation incomplete.

Check `resolve` and `traverse` alongside the actual `stat`, `enumerate`,
`file` and `read` outcomes, including misses. Match aliases by the
resolved path and backing object, offset and range when present.
Listing sizes and links follow the native stat model. The effective
owner class, caller and view digests, access decisions, umask and
published modes describe the native view. They cannot establish the
identity, inherited group or allocation of a different filesystem.
Staging alone does not publish a file. Check publication or rollback.
This stream covers the native workspace boundary. Calls inside an
interpreter on its private values need separate evidence.

Reject gaps, truncated or detached streams and mismatched counts.
The workspace stream permits 1024 events and 128 KiB of encoded events
per job. Check the enclosing dispatch and complete serial transport
independently. Keep these builds out of timing measurements.

Each executed interpreter call supplies its own `{call,pid,jsonl}` in
`observation.language`. Encode the decoded `jsonl` string as UTF-8,
retaining every LF. Join by activity and dispatch call ID, verify PID
against the workspace and check the producer's frame sequence, nesting,
end and seal independently. Workspace events include the cumulative
`language_bytes` across all streams when nonzero. The observer shares
8 MiB plus 1 KiB for framing across the job. Loss marks the observation
incomplete. A complete transport can still contain a producer-reported
failure. Require a valid seal with null loss for each executed call.

### Directory modes in a private workspace

The native view has one owning principal and group. Access checks use
the owner's bits even when group or other bits are more permissive.
A new subdirectory inherits its parent's setgid bit at creation,
including intermediate directories and directory deltas. A regular
file inherits no special bit. Changing the parent leaves existing
children alone. Use chmod g+s or chmod 2775 to set the bit on a directory.
Use chmod g-s or an explicit five-digit mode such as 00755 to clear it.
A four-digit 0755 preserves it. The test -g predicate reads the stored mode.

The directory bit does not grant access or switch identities. The native
view does not map Linux numeric credentials, foreign groups or ACLs.
A mkdir event records its requested mode. Inspect the resulting object
with stat to distinguish inherited bits from the request.
