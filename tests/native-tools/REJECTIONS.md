# Recorded lookup failures

The independent driver calls `expected_rejections.bind` **before sending any
input** and `verify` after capture. Both functions only read files. They run
no command from a recording, start no VM and submit nothing to a checker.
Use the same API for preflight, the formal check and reporting.

Run from the repository root with `tests/native-tools` on `PYTHONPATH`.
Use the existing gateway environment including `AGENT_OS_REPLAY_EVIDENCE`
and Pillow for recorded images. The following command checks the harness
using generated inputs only.

```sh
(cd tests/native-tools && python3 -B -m unittest test_rejections)
```

## Freeze the inputs

```python
from pathlib import Path
from expected_rejections import bind, verify
from registration import fingerprint

bound = bind(Path(bundle), bundle_sha256=registered["bundle_sha256"],
             script_sha256=registered["script_sha256"], candidate=candidate,
             path=original_path, positive_outputs=oracles, routes=routes)
pin = fingerprint(bound)
```

* Use the original recorded package and the two independent registration
  digests. The input directory contains `bundle.json` and `blobs/`. The script
  blob binds the full operation arguments, call IDs, subsequent historical
  tool results, snapshot and final artifacts. The logical sequence hash alone
  does not cover the historical replies. Permissions come from the sealed
  layout, with every attachment verified against its original bytes.
* Supply the independently established effective PATH and a map of command
  basenames to native package names for non-core routes. For example, use
  `{"python3": "language"}` for a language interpreter. The driver must have
  independent evidence for the PATH in use. The gateway serial summary only
  exposes argument types and lengths.
* `candidate` contains `agentos_sha`, `wagent_sha` (full Git IDs), `elf_sha256`,
  `multiboot_sha256`, `cpus` (ordered host CPU list), `memory_mib`, `width`,
  `delay` and `seed`. Use the frozen model-I/O budget and registered deadlines.
  `oracles` maps each negative guest coordinate (`"round/call"`, zero-based,
  including declarations) to an independent SHA-256 of the exact expected
  combined output of the corrected call. An oracle cannot come from the run
  being checked. Both checksums and the control inputs belong in private storage.
* Store the canonical binding and its pin in the independent driver's pre-run
  record. Keep the original snapshot read-only. Never derive the plan, the
  set of failures, their causes, a positive oracle or a replacement pin from
  a candidate result. If binding raises, stop the check as blocked. Missing
  evidence gives no credit. A digest in an untrusted response cannot establish
  pre-registration or the candidate's identity.

The binder compiles the complete expected entry and return order of the
recorded foreground lists. It covers literal commands, short-circuit lists,
simple redirection, heredoc input, direct shell scripts, a later execution
permission change and an explicit echo of the previous status. It checks the
recorded process header separately from the output. A missing search result
requires the recorded lookup diagnostic and its operand. A permission failure
requires the original non-executable file, an accessible parent chain and
the diagnostic for that path. For a successful outer shell the recorded
continuation must also print the failed status. Every expanded argv is bound
using the guest's length-framed byte digest. The complete command has its own
digest. No status, command name or workload index grants an exemption.

This entry is scoped to the recorded foreground packages with a single
declared file in a workspace archive. Unsupported or ambiguous expansions,
missing historical observations, unregistered subprocesses, background workers,
sessions and incomplete trees cannot grant an exception. The ordinary
worker and terminal checks remain in the strict path.

## Capture separately

Run the original plan unchanged. In a **different untimed run** for each
key in `bound["controls"]`, invoke one `native_run` with the private
`bound["controls"][key]["args"]`. Preserve the image, inputs, resource
limits, workdir and deadlines. Use a fresh workspace, distinct activity,
launch and directory per control. Keep controls outside the original journal,
outputs, grade and measurement. Do not send any expected tree or output to
the guest.

* A PATH control runs only the missed argv with the native search directory
  prepended. Its command includes the PATH assignment. No attachment changes.
* A mode control supplies a separate initial layout with only the target's
  owner execute bit added. Run the original command and its continuation.
  Running an extra chmod inside that job changes the tree and is rejected.

Each arm is a pair `(Path(directory), seal)`. The driver supplies the seal
from its independent launcher and collector. It contains `binding_sha256`
(the pre-run pin), `agentos_sha`, `wagent_sha`, a unique nonempty string
`run_id`, `role` (`"original"` or the control coordinate), boolean `timed`,
`input_sha256` and `stages`. Controls require `timed=False`.

Calculate `input_sha256` from **what was sent**, never by copying an expected
hash. Use `fingerprint` on the following dictionary. Hash each transmitted
file's bytes and retain absolute paths and integer modes. Use the effective
PATH at the lookup. Include the original registration identities in both arms.

```python
sent = dict(bundle_sha256=bundle_hash, script_sha256=script_hash, path=effective_path,
            initial=file_hashes, layout=dict(files=file_modes, directories=directory_modes))
if role == "original":
    sent["plan_sha256"] = fingerprint(actual_native_plan)
else:
    sent["args"] = actual_native_run_args
seal["input_sha256"] = fingerprint(sent)
```

`stages` maps every required filename to its raw SHA-256 at collection time.
Keep the seals outside the evidence under review. Both arms need the original
`native-launch.json`. The original directory is the gateway data directory
with `capture.json`, `logical-plans.json`, `tool-results.jsonl`, `delay.jsonl`
and `gateway-outputs.json`. Each positive directory needs `observed.json`
(one item with `turn=0`, `call=0`, `tool="native_run"` and the full job in
`result`) and `observed.json.trace` (raw JSONL). Preserve the serial
tool-call, native-dispatch and completion, including all nested events.
A summary or a slice of a multi-command run cannot substitute for isolation.

## Record both verdicts

```python
from evidence import read, records
from receipts import CommandUnavailable, pages

root, seal = original
rows = read(root/"capture.json")["rows"]
plan = read(root/"logical-plans.json")[bound["task"]]
try:
    strict = pages(root, rows, plan, True, records)
except CommandUnavailable:
    strict = "CommandUnavailable"
except ValueError as error:
    strict = type(error).__name__

# Always run the complete, independent check. Never promote the strict error.
report = verify(bound, pin=pin, bundle=Path(bundle), original=original, controls=controls)
```

`controls` maps each coordinate to its own arm pair. Verification rechecks
the source after capture. It joins the launch, serial order, request and
page chain, activity tickets, all command trees and final workspace. Every
recorded CLI output is compared byte for byte after its process header.
Image metadata comes from the original image. The selected file contents,
mode and directory list must match the original artifacts. No diagnostic
line-number, listing or whitespace differences are ignored.

Only `state == "expected-rejection-verified"` confirms the negative behavior.
`expected` contains the historical negative identities. `details` contains
the matching original tickets, statuses, causes, command and output digests,
and the positive tickets when available. `executed` counts implemented
original entries, `rejected` counts failed resolutions, `propagated` counts
outer shells marked unimplemented solely by their propagated exit, and
`unverified` counts unconfirmed entries. Positive executions earn no credit.
Any error blocks the evidence set and credits zero. An untrusted binding has
an unknown denominator (`null`). `observed_implemented` and
`output_mismatches` are diagnostics only. Preserve the strict result, original
checker verdict and measurements independently. This report never grants
performance eligibility. Rebuild the binding and collect both arms again on
any candidate or image change.
