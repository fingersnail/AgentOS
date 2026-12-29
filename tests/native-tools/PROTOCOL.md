# v1 and owned byte acceptance

Run from the checkout with the offline Rust toolchain, llvm-tools-preview and
Python 3.11+ (including sqlite3). Follow the private scratch rules in README.md.
The protocol check is separate from both registered execution modes. It does
not build images, open a VM, change an assignment or grade a task.

```sh
source scripts/env.sh
python3 -B tests/native-tools/test_protocol.py
python3 -B tests/native-tools/protocol_check.py --candidate HEAD \
  --raw core data language build --build-only --out "$SCRATCH/compile"
python3 -B tests/native-tools/protocol_check.py --candidate "$COMMIT" \
  --raw core data language build --out "$SCRATCH/compare" \
  --point "$PAIRED/w1-none" --native "$NATIVE_ELF" --original "$ORIGINAL_ELF" \
  --script "$VERIFIED_SCRIPT"
```

The first invocation tests the checker with generated records. The second
compiles the frozen v1 driver and a candidate linking all four byte adapters.
On older revisions omit `--raw` or name only linked adapters. The same four
wire entry points and Session probes remain available. Specifying an unavailable
adapter results in a build error. No other package substitutes for it. The full
run requires all four. Omitted byte adapters and absent guest evidence leave
the corresponding cases unverified. Build-only success means both binaries
linked. It records no behavioral pass.

The driver uses git archives of 1d31c51ac837eb68834f3b88cd84c1caaa56a507
and the resolved candidate, independent scratch Cargo projects, the same probe
sources, locked registry versions and the same 30-second per-process watchdog.
Fetch the referenced commits and cache their dependencies before offline use.
Each child takes one generated input. Saved inputs, receipts, logs and interval
profiles are private. Inspect `protocol.json`, then `CASE/result.json` and the
arm directories. Normal suite exits are 0 for complete, 1 for failures and 2
for incomplete evidence. Interrupted builds leave the initial unverified report.
Do not discard timeouts, contention, failed commands or incomplete points.

The Session view supplies the implicit workspace root with mode 0755 unless
the fixture specifies its permissions. Dependency discovery compares the
missing inputs for a sparse view and again after supplying the requested leaf.
The execution always receives the complete fixture.

## Contract and difference list

There are 38 generated probes per owner. For every wire probe, compare the
original and candidate Option result, status, both byte streams and all delta
paths, modes, bytes and removal order. Strictly parse v1 with cases.py. JSON
object order and whitespace have no semantic weight. Raw fixtures are assembled
before measurement and converted back only after the interval. A valid byte
payload can contain NUL and invalid UTF-8. The command stays UTF-8.

| Input | Original wire behavior to preserve | Byte comparison |
| --- | --- | --- |
| Complete, permissions, alias, paths, mode, argument count, decoded limits, tree/file changes | Each owner's exact observed result including diagnostics | Equal fields, plus independent read and delta checks |
| Unknown command without slash | None | None and no owner |
| v=0 or 2, empty argv | Explicit error | Same error |
| Missing env, stdin_b64, files or dirs | core, data and language use defaults. build requires the fields | Compare with explicit empty values. For build, dropping files or dirs also prevents the recipe |
| Extra request or file key | data rejects it. Other owners ignore it | Keys have no representation. Project the valid part, require success on data |
| Missing v, argv, cwd or mode, broken base64, duplicate v, invalid JSON text or v=256 | Explicit wire error. build historically parses a u16 version | Wire only, never count as a native call |
| Padded JSON at limit −1, limit and limit +1 | 2 MiB core, 3 MiB data/build, 4 MiB language | Above limit the transport rejects an otherwise valid command. Require byte command success |
| argv counts 1023/1024/1025 and decoded input ±1 around 1 MiB (language 2 MiB) | Keep package diagnostics including output limits | Compare without changing the quota or coalescing error messages |

The report lists `wire_diff`, `native_diff`, projection reason and ownership.
An explicit projection never excuses a change to the wire response. Absolute
command spellings are also exercised. The session repeats python, python3,
python in order. Nested Make prerequisites must reach the leaf without reading
an unrelated file. Both inputs APIs must agree without duplicate paths.

## Activity and measurement

The host Rust process links the actual libraries to test their API. The test
Workspace supplies only fixture bytes and records stat, read, write and failure
events. A successful two-write control records the poll count at the first write.
The replay must reproduce the same event prefix through preflight of the
second path and trip before any write, ignoring later control polls.
The separate second-write fault must expose exactly the first write and a
diagnostic. A delayed read arms cancellation before returning. A loop and a
recursive SQL join first run to a known sum, then receive sticky cancellation
midway through the observed polls. Sparse SQL cancels on the first delayed page.
The asyncio timer wakes early, then at the deadline. The interrupt case raises
Workspace.interrupted during the wait, separately from Context.cancelled.
Check status 130, KeyboardInterrupt where applicable, and no late delivery.
This tests the Ctrl-C handler boundary. Physical key routing requires guest
evidence. The no-clock path must give the original timer diagnostic. The PID
probe requests a non-default process identifier.

* Request and reply sizes are actual wire lengths. Raw input sizes count stdin
  and file payloads. Read and write counts sum completed Workspace transfers.
  An 8 MiB cold SQLite tail stays on disk behind read_exact_at. Record offsets,
  byte totals including repeats and unique 4 KiB pages. Reject a whole-file
  request, missing page evidence or 1 MiB of reads for the tiny lookup.
* The allocator reports live bytes at entry, peak growth and cumulative requested
  allocation sizes including reallocations. These include the test event log.
  They do not measure stacks, page cache, RSS or every internal memcpy.
  The instrumented wall interval is diagnostic. Do not infer guest speedup.
* Rust LLVM counters reset immediately before the call. The driver saves an
  interval profile before output serialization and runtime exit. llvm-profdata
  reads dynamic function counts for serde_json and base64, with separate
  to_vec, from_slice, Engine encode and decode counts. Family counts include
  helpers and monomorphizations. Calibration requires both a positive round trip
  and a zero-codec byte copy. The baseline sed session transfers 32 KiB each
  way through typed data requests, with positive Base64 counts and zero JSON
  counts. The baseline language delivery must exercise both codec families.
  Metered raw deltas and inner session probes require zero. The base64 command
  itself legitimately encodes data and is excluded from that binary-payload
  assertion. Counts cover instrumented functions only. Missing profiles,
  controls or adapters provide no evidence for a zero.
* Host probes cannot establish OS isolation. Supply an existing paired.py point,
  the exact ELF pair and verified script. The checker reopens both original
  receipts and their stage log, checks digests, KVM topology, tools, volumes, native calls, matched
  delays, replies, delivery and checker outcome through evidence.py. Keep the
  build provenance linking the supplied ELF to the candidate. One point covers
  only that image and workload. Use the README matrix for 1/16/128, seeds,
  CPU, RSS, wall time and route coverage. Do not promote host-only results to
  native guest coverage or mix them into the original score. Without linked
  [inner execution evidence](FINAL.md) this case stays unverified.
