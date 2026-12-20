# Native acceptance checklist

A static index certifies which inputs and launch plans the framework can
resolve. Only saved execution receipts can establish guest behavior. Keep the
original controller, scoring, frozen inputs and historical attempts intact.
Use the [private scratch setup](README.md) and the parser packages in
[the inventory](COVERAGE.md). Keep all generated files outside both checkouts.

For recorded shell failures, [bind the recording and control oracles](REJECTIONS.md)
before sending any input. Preserve the strict error. Recheck on every candidate.

## Before guest execution

Run from the repository root with the approved offline toolchain. Supply the
read-only registration root as `REGISTRATION` and a new private `SCRATCH`.
Use the same frozen candidate throughout. The following checks launch no VM.

```sh
export PYTHONPATH="$SCRATCH/libs${PYTHONPATH:+:$PYTHONPATH}"
python3 -B scripts/check-candidate.py "$COMMIT"
(cd tests/native-tools && python3 -B -m unittest test_final test_harness test_protocol test_inventory)
python3 -B tests/native-tools/full_matrix.py index --registration "$REGISTRATION" --out "$SCRATCH/index"
python3 -B tests/native-tools/protocol_check.py --candidate "$COMMIT" \
  --raw core data language build --build-only --out "$SCRATCH/link"
python3 -B tests/native-tools/probe.py --seed 17 --build-only --out "$SCRATCH/link-wire"
```

* `index.json` records both input CSV digests. Resolve A at a location matching
  its manifest digest. Reconstruct B from the matching A, signed script and
  per-turn native steps, then verify the B digest. Preserve both the physical
  blob key and the logical sequence digest. Check every ordinal and operation
  against the actual gateway plans before hashing both plans.
* Follow `bundles[].turns[].operations[]` to `guest_calls[call]` for the exact
  guest tool and argument digest. Eighteen initial declarations have no source
  operation. Follow `commands[]` by CSV line, zero-based turn, operation, source
  and edge for name, option family and dependency chain. Replacements,
  historical adapters, comparator code, unresolved edits and branches carry
  zero execution credit. The script and source scan stay private.
* `cells[]` joins the effective registration to the real campaign command
  builders in one unfiltered expansion of the six active groups. Require
  every cell and arm in order. An empty or unregistered B placeholder fails
  this check. `summary.schedule` includes the deduplication aliases.
  No controller is started here.
* `checklist.json` enumerates probe IDs directly from the generators. Inspect
  this file for package selection, schedules, activity cases and prerequisites.

### Frozen denominators

The 36 tasks have 36 A and 20 B bundles, 410 rounds and 503 operations.
B comprises 2 program-only, 14 mixed and 4 shell-only bundles. Of 341 exec
operations, 307 route to ordinary commands, 4 open terminals, 5 are rejected
before spawn and 25 route to program streams. Add eight session observations
(4 polls, 3 joins and 1 interrupt), two image observations, eight workspace
writes, 38 explicit declarations and 106 protocol operations. A denial checks
the denial receipt only. The blocked command earns no credit. A source file
delivery proves no invocation of its contents.

| Group | Cells | Evidence required |
| --- | ---: | --- |
| E0 | 3 | Baselines and publication identity |
| E1 | 560 | Terminal pairs, all original arms, clocks, checks and native guest receipts |
| E2 | frozen | Preserve existing inputs and checks. No new recording |
| E3 | 30 | Guest and peer trace replay, including original work and effects |
| E4 | 2 | Subscription and dependency-graph mechanisms |
| E5 | 65 | Waiting, wake, calls, edits, recovery and throughput |
| E6 | 104 | 72 model-I/O switches, 28 native A/B comparisons, index, context and two original traces |

All 764 cells retain their original checks. Reuse only the aliases established
by the controller. E3 and E6 context, original trace and trace ablation account
for 33 effect cells. A simulated `q1_effect`, elapsed wait, replayed text or
matching final answer gives zero command credit. E4 graph topology also gives
zero tool credit. For a command present in a trace require separate native
receipts. Keep Linux references, host orchestration, packaging and external
verifiers outside the guest numerator.

## Execution after all owners are ready

Only the designated driver starts the batch. Keep one candidate, original
images and same-input comparisons. Retain all failures, timeouts, partial
outputs, rechecks and slow samples. Never filter on host load.

1. Run the repository's standard `scripts/check.sh` checks, including Rust,
   Node, Python, interface, QEMU and firmware checks. Keep compatibility tests
   separate. Verify both stock and probe kernel build records.
2. Follow [protocol acceptance](PROTOCOL.md) with all four raw adapters.
   Account for 38 cases each, 152 total, plus calibration, nine session and six
   raw activity probes, and one paired guest isolation review. Keep all 169
   outcomes, including missing evidence. Supply a command-bearing paired point
   and its pinned images and script for guest isolation.
3. Run [public guest cases and workers](README.md) under the exclusive VM
   lease. Use `--seed 17` for all 61 dispatch cases. Run each package separately
   with `--package` and every corresponding `--case` in `ownership`, including
   the automatic rejection challenge. Check two isolated workers, negative
   Linux, volume and host access, and timeout with no late write.
4. Run the paired diagnostic below and reopen its evidence. Run the six
   registered groups via the existing campaign with `--native-tools` and
   original scoring. Check native collection on both model-I/O and A/B sides.
   Never substitute the diagnostic pair for the formal Linux comparison.
   Reconcile planned, attempted and graded cells with the index.

### Paired E1 differential

Use different original and native ELF files. Pass the pinned verifier cache
and any required `--checker-volume` to `run`. The original command guest and
verifier can use the original tooling. The native guest has no tool volume.

```sh
python3 -B tests/native-tools/full_matrix.py run --registration "$REGISTRATION" \
  --original "$ORIGINAL_ELF" --native "$NATIVE_ELF" --cache "$CACHE" --out "$SCRATCH/pairs"
python3 -B tests/native-tools/full_matrix.py review --registration "$REGISTRATION" \
  --original "$ORIGINAL_ELF" --native "$NATIVE_ELF" --batch "$SCRATCH/pairs" --out "$SCRATCH/review"
```

Each bundle uses three repetitions at width 1, one at 16 and one at 128,
each with none and uniform delays. This gives 336, 112 and 112 comparisons
by repetition, in 168 line/repetition folders. The older 504-point diagnostic
adds recorded delay and lacks the two extra single-lane repetitions. Preserve
seed 17, 4096 MiB per guest, registered CPU groups, original deadlines and
alternating arm order. Report CPU ns, peak RSS bytes and wall ns as measured
for each arm and route. Formal controllers retain their own resource settings.

`attempts.jsonl` covers each paired process. `stages.jsonl` covers collection
and grading on both sides. Require exactly one start and one successful end
for each stage. Never resume into these directories. The existing native
launcher checks CPU affinity and Multiboot identity before exec. Reopen its
actual argv, kernel and guard digests, compare the saved launch to both
collection and trial, and reject alternate transports, tool disks and mounts.
The comparator uses its own launch receipt. This assumes trusted builds, QEMU,
host and original verifier.

Match ordered serial calls and completions with the plan, logical rounds,
full replies, terminal activities, complete pages and their byte hashes.
A later request can retain a prior identical result. Duplicate execution,
changed history or a missing stage fails. Reopen the raw delivery and original
checker input and first verdict for each lane. Preserve checker rejection
separately from an unavailable command. A successful recheck cannot replace
the first verdict.

### Inner execution evidence

The outer serial `native_run` pair alone leaves inner dispatch unverified.
For each command-bearing lane the checker compares the audit in the two
immutable stages, then checks `mechanisms.tool_audit.native_dispatch`.
Its ordered `jobs` must match each non-denial
`native_run` by `coordinate=[round,call]`, `activity` and `command_sha256`
of the exact UTF-8 source. A job has a nonempty stack-balanced `events` list.
Each `enter` needs a fresh integer id, parent id (null at root), tool, route
(core, data, language, build, program or workspace), interface (bytes, program
or workspace), attempt 1 and implemented true. Each `return` needs the matching
id and integer status. Each return must preserve any repeated tool, route and interface fields.
The same retry and fallback checks apply to both ends and the enclosing job.
A script may handle a genuine nonzero status with a separately identified
command. An incomplete output poll alone leaves the route unidentified.
A missing child return, internal v1 call, retry, host
result, simulated event, fallback or status 126/127 fails. Synthetic records
exercise the checker only. Never reconstruct this evidence from static edges.

For foreground processes the serial tool must succeed. A `process_exit`
classification requires a completed process and the exact registered nonzero
exit. Check `shell_exit_codes` first, then the registered preview, defaulting
to zero. Cross-check the gateway state and typed exit, the final contiguous
page and the worker's root return. An intermediate running observation is
insufficient. A terminal control reuses the opener's ticket with the next
control number. Its handler must return zero. Check the process state and
exit separately, including a registered interrupt. A missing delivery or
failed original checker still fails the comparison.

For a linear trace require `complete=true`. The current guest clears this flag
when it emits `native_children`. In this case require a complete serial log,
every registered foreground job, a returned `wait` in each participating
shell and a complete group for each parent. Bind groups by coordinate and
activity, then consume exactly one complete, attached worker tree per
declared PID. Each child starts at the workspace `child` event and must
contain an actual command. PID and event IDs may repeat on different
tickets. A parent interrupt cannot replace a missing or detached child.
Count calls only after every stack and group closes.

To diagnose a saved, unprojected native dispatch log, run the following from
`tests/native-tools` with `LOG` pointing at a private JSON object containing
the original `dispatch` array. This checks all its background groups without
launching a guest.

```sh
python3 -B - "$LOG" <<'PY'
import sys
from pathlib import Path
from evidence import read
from receipts import raw_workers
print(list(raw_workers(read(Path(sys.argv[1]))["dispatch"]).values()))
PY
```

Raw records distinguish absent, wrong-ticket, wrong-PID, duplicate and
detached returns. The guest projection can discard a duplicate or foreign
record before emitting a group. A missing slot in that group fails as
missing evidence. Never infer its cause without the original records or
use a diagnostic to fill in the registered audit.

Inspect `comparison.json` for attempted, matched and missing points, route
counts, raw metrics and unverified lanes. A complete delivery comparison with
missing inner evidence returns 2. A failed stage or mismatched comparison
returns nonzero. Exit 0 requires observed dispatch where applicable. Even
observed dispatch cannot certify an unvisited branch. Per-family enclosing
matches remain separate from execution credit. Archive the entire private
evidence tree and report the first discrepancy with its line, repetition,
width and delay.
