# Native tool acceptance

Use the [full checklist and static trigger index](FINAL.md) to review the
registered workload, controller commands and native launch evidence.
See [protocol acceptance](PROTOCOL.md) for the frozen v1 comparison, byte
adapters, activity faults, profiling controls and guest evidence requirements.
Use the [independent lookup-rejection check](REJECTIONS.md) for a recorded
negative. Keep the strict outcome, execution counts, grade and timing separate.
For predeclared environmental differences, use the separate [offline capability review](ENVIRONMENT.md).

This opt-in test path leaves the A/B registration, scoring code, deadlines and
ordinary regression entry points unchanged. Start with [the inventory](COVERAGE.md).
The host programs below prepare inputs, drive QEMU and check evidence. They do
not implement guest commands. No recording or expected answer is part of this tree.

Use an offline toolchain, Python 3.11+, Node 22, GNU binutils, QEMU and the
dependencies of the existing terminal gateway. Run from the repository root.
Use a fresh private directory for every run. On the results host create
`SCRATCH` under the approved per-user scratch root, with mode 0700. Keep generated
reports, model logs, reconstructed manifests and any captures there. Never put
them in a checkout. Keep the pre-existing short socket and lease paths.

```sh
umask 077
export TMPDIR="$SCRATCH" TMP="$SCRATCH" TEMP="$SCRATCH" XDG_CACHE_HOME="$SCRATCH/cache"
export CARGO_TARGET_DIR="$SCRATCH/build"
source scripts/env.sh
python3 -B tests/native-tools/test_harness.py
PYTHONPATH="$SCRATCH/libs" python3 -B tests/native-tools/test_inventory.py
```

The first command checks the checker using synthetic records, including denial
of altered commands, delivery paths, CPU shape, extra disks, ELF outputs, tool
substitution, lost replies, changed bytes, bad base64 and incomplete matrices.
The second uses the parser packages listed in the inventory. It checks nested
pipelines, command substitution, Python subprocesses, edited Make recipes,
recursive sources and dynamic gaps. Neither produces workload evidence.

## Public nonregistered inputs

```sh
python3 -B tests/native-tools/probe.py --list --seed 17
python3 -B tests/native-tools/probe.py --out "$SCRATCH/wire" --seed 17 --case stdin-3 --case workspace
python3 -B tests/native-tools/probe.py --out "$SCRATCH/ownership" --package core --case missing --case relative
python3 -B tests/native-tools/probe.py --out "$SCRATCH/all-wire"
```

`probe.py` builds an isolated offline Multiboot test program from `probe.rs`,
`probe.ld` and the real `wagent_native_core::dispatch`. Only its scratch manifest
and lockfile are written. `--build-only` stops before boot. A fresh single-CPU
TCG VM receives exactly one v1 request as its sole module, with no disks, NIC,
Linux tool image, host filesystem, answer or model channel. It returns the raw
JSON on debugcon and exits via the debug device. The shared VM lease is mandatory
on remote workers. On local systems without that kit this probe takes the
standard physical-core lease. A VM timeout or absent response always fails.
This ABI test measures neither the OS scheduler nor KVM performance.

Use `--package core|data|language|build` with named cases owned by that
package to link its `invoke` directly. The harness also sends a generated
unowned command and requires None with no output. An assigned case returning
None fails, including an error case. A missing crate fails at build time.

The printed seed reproduces random bytes, names, numerical inputs and program
constants. `--case` is repeatable. See `cases.py` for each expected result.

* `stdin-*` checks zero length, base64 padding, page boundaries, binary content
  and a long response. `relative`, `sparse`, `cwd-env`, `pipeline`, `exit`,
  `stderr` and `unknown` check v1 field semantics, status 23/127 and independent
  streams. The gateway's combined preview alone cannot check stderr.
* `invalid-*`, `arg-limit`, `missing` and `no-*` check paths, duplicate file and
  directory roles, traversal, mode, encoding, limits, permission errors, process
  and volume access, and rejection of ELF. Failure must be explicit.
* `workspace` and `copy-rename` pass only observed deltas to the next invocation.
  Check mode changes, removal, preservation and errors. `nonzero-delta` checks
  committed effects before an error. Unexpected files fail.
* Text, binary, database, editor, child process, compiler and proof cases
  exercise fresh data. `compile-run` feeds the same newly built executable two
  inputs. `compile-error` and `proof-error` cannot pass by reporting a missing
  command. These tests can fail while the corresponding port is pending.

`v1.json` lists results by name. Mismatches show the step, expected result and
actual status, output or delta. Repeat using the printed seed, failing case
and a new directory.

## Private workers in AgentOS

Build the regular kernel and a separate kernel with `model-harness/native-tools`
in distinct target directories as described in
[the core README](../../tools/native/core/README.md). Use the original registered
kernel for the comparator when evaluating a frozen registration. The following
commands require the configured remote VM kit and exclusive shared VM lock.

```sh
python3 -B tests/native-tools/worker.py --kernel "$NATIVE_ELF" --out "$SCRATCH/workers"
```

`worker.mjs` uses `fixedBatch` and the regular QEMU gateway with no toolbox or
volume. Two workers use the same private names and different random values.
Verify cwd, environment, pipeline output and persisted bytes across
`native_run(command,cwd,session,wait_ms,lifetime_ms)` start/resume/end/once,
including the exit code of a failing command. Challenge unavailable Linux,
volume and host paths and a job that exceeds its lifetime. Require timed_out,
a null exit code and no late write. `worker.log` contains the failed assertion
or launch error. The model driver sends only the next call and checks each
response before acknowledging a challenge.

## Frozen differential

Use the private CSV line number from the inventory. A is opened in place.
B is reconstructed in scratch and digest-checked. Supply the existing verifier
cache and, only when pinned by the manifest, `--checker-volume PATH`. The
reference command runs in the original AgentOS QEMU guest with its Linux
tooling. The second guest uses the opt-in native path. Both use the same bundle
and original grader. Keep the original replay evidence and checker dependencies
available in the authorized environment.

```sh
PYTHONPATH="$SCRATCH/libs" python3 -B tests/native-tools/paired.py \
  --registration "$REGISTRATION" --line "$LINE" --original "$ORIGINAL_ELF" \
  --native "$NATIVE_ELF" --cache "$CHECKER_CACHE" --out "$SCRATCH/pair"
python3 -B tests/native-tools/coverage_report.py "$SCRATCH/inventory.json" \
  "$SCRATCH/pair" --out "$SCRATCH/coverage.json"
```

For one diagnostic point append `--width 1 --delay none` to `paired.py`.
The diagnostic one-line matrix uses 1/16/128 workers, none/uniform/recorded delay, the
gateway's fixed seed 17 and 4096 MiB per VM. Use `--memory-mib` for both arms
together. Run under the registered CPU leases, respectively 16–17, 14–17 and
10–17, with one guest vCPU per selected CPU. Require KVM. Collection runs
sequentially in alternating arm order. The checker runs afterward, outside
the QEMU measurement window. The supplied volume remains available to the
original verifier. Native launch rejects a volume, boot files and unexpected
host channels. `guard.py` checks actual emulator arguments after the gateway
and accounting wrappers. The current native gateway records the launch once.
CPU placement and loopback port discovery use two private Unix QMP listeners.
The guard checks their order, addresses, server mode, private parent
directories and the scenario's selected socket before exec. The offline check
verifies the argument layout again. Arbitrary monitor endpoints, additional
listeners and TCP monitors are rejected. Set `AGENT_OS_LINUX_TOOLS` to the
existing offline toolbox directory for reference collection when the toolbox
builder is unavailable. The paired launcher never passes this directory to
native collection or grading.

For remote paired comparisons, select the existing networkless checker VM
before collection with both `--checker-image` and `--checker-image-sha256` on
`paired.py` or `full_matrix.py`. Supply the same pins for matrix review. The
digest follows `campaigns.rebuttal.quality_check.image_identity`. Both arms use
the independent grading lease after timing. Omitting both options selects the
host checker. A failed sandbox start never switches the checker or earns credit.

The original kernel can emit transport-only serial shell acknowledgements.
These require the matching hashed process pages, including state, typed exit
and complete output. Standalone serial audits and native receipts still require
the full process outcome.
The comparator uses the test shim. Both plans are pinned before boot. The gateway still needs
its fixed loopback model/control transport. The trust boundary includes QEMU,
the measured kernels and the existing gateway and checker. This is not an
attestation against a compromised kernel or host.

For every lane require registered logical hashes, actual ordered tool-call and
tool completions, full command replies, unchanged delay draws and targets, a
real delivered file and a passing original first check on each side. The
original checker enforces exact content where the task requires it. Verify
each submission against its own archived bytes and checker digest. Require
the same command statuses and complete authenticated output on each arm.
Report raw delivery equality, command output differences and the original
byte-matched subset separately. Require strict v1 stream
checks separately. The checker uses the original criteria, budget and workload
even for file-only submissions. Results are deliberately incomplete for an
unimplemented interactive adapter, missing final tool evidence, paging without
a full response, missing timing or an unavailable recorded delay. A difference
can occur even if both graders accept nondeterministic artifacts. The original
score remains intact. Protocol probes still require byte equality.

The fixed gateway reads its per-worker journals in filesystem order. A
reply repeated in conversation history must have identical bytes and a
distinct request number on every occurrence, regardless of journal order.
Tool execution order is checked against the serial events in each lane.

Inspect `report.json`, the point's `settings.json`, `stages.jsonl`, arm logs,
the comparator’s `launch.json`, the candidate’s `native-launch.json`,
`capture.json`, `trial.json`, `tool-results.jsonl` and `process/usage.json`.
A failed point also has a private `.failure` traceback. Repeat with that point's
width, delay and memory in a new folder. No implicit retry or replacement.

Pass multiple output directories to `coverage_report.py` to reopen evidence
across the registration. It rejects duplicate points. All 56 bundles remain
in the denominator at each requested width and delay. Missing points give
nonzero exit status. The default denominator is 504 diagnostic points.
The effective registration uses 560 points with different repetitions. Use
[full_matrix.py](FINAL.md) to keep repetitions separate. `--delay` restricts
the requested delay set explicitly. Reports retain raw emulator CPU (user +
system ns), peak RSS bytes and wall ns with medians and ranges by route and
resource point. No scaling is applied. Stream, native library, mixed, fallback,
workspace-only and unidentified lanes remain separate. `enclosing_matches`
counts matched calls containing each statically discovered dependency.
A successful enclosing call cannot prove every branch or indirect command ran.
Unresolved dependencies earn no credit. A workspace-only source delivery
cannot certify execution of that source.

With native isolation and serial tool auditing enabled together, the guest
also emits native worker dispatches. The gateway joins each worker to its
reply by OS activity ticket within the run. Each job carries the original
command digest, its round and operation coordinate and the ordered call
events. Check the job digest against the registered command before using
the events. A missing or duplicate ticket, an incomplete job or an
unresolved call cannot certify the corresponding execution. Terminal
operations reuse the original ticket with a separate control number and
input digest. The terminal handler's status describes acceptance of the
request. A pending control does not imply a successful process exit.
Inspect the reply's process state and exit code separately. Independent
background stacks are retained in `native_children` under the ticket
and PID. The checker verifies the parent wait and each child separately.
Missing, detached, mismatched or repeated children invalidate the group.
See [the receipt checks](FINAL.md#inner-execution-evidence) for registered
nonzero exits, terminal controls and raw worker diagnostics. Denial
adapters are retained separately and contribute no command coverage.
These events cover the shell's direct dispatches and executed native make
recipes. Imports and other calls inside a package require separate evidence.
Exit status, complete
output, delivered files and checker results remain independent checks.
