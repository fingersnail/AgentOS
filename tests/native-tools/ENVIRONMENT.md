# Independent environment review

This optional offline audit applies to recordings with a proved lookup
rejection. It has no runner, retry, grade, or effect on the acceptance gate.
First check the synthetic mutations in this directory with
`python3 -B -m unittest test_environment test_rejections`. Retain the logs.
No conclusion transfers to a later candidate. The Python session limit is
1,000,000,000 steps with unchanged accounting, cancellation, time, memory and
16 MiB writable quota. Capacity changes earn no speedup.

## Driver interface

Use [the original binding and closure procedure](REJECTIONS.md) throughout.
Before dispatch, freeze an independent observer plan covering the instrument
identity, input and reference artifacts, measurement methods, permitted
sources and scope. Keep that evidence and all pins outside guest control.
Do not use candidate output to produce any reference, rule or oracle.

```python
import environment_review as env
from registration import fingerprint

# Before dispatch, using expected_rejections.bind and its original pin
policy = env.bind(bound, pin=pin, bundle=bundle, rules=rules,
                  observer_sha256=fingerprint(observer_plan))
policy_pin = fingerprint(policy)
# Persist policy_pin in the independent pre-run record. Include it under
# environment_sha256 in the original launch seal, preserving all stage pins.

# After closure, use the separately sealed measurements and their trusted pin
report = env.audit(bound, pin=pin, bundle=bundle, original=(root, seal),
                   controls=controls, policy=policy, policy_pin=policy_pin,
                   measurements=measurements, measurement_pin=measurement_pin)
```

A binding error blocks dispatch. The driver authenticates the pre-run pins,
observer and measurement archive independently. A hash supplied by the guest
or calculated from untrusted evidence at review time proves no provenance.
Keep private inputs, policy (includes historical bytes), telemetry and results
in protected storage. Do not reconstruct a missing pre-run seal retrospectively.

The measurement object carries `environment_sha256`, `observer_sha256`,
`candidate`, `input_sha256`, `original_run` (launch run ID), a distinct nonempty
`observer_run` and `observations`. Use `fingerprint(measurements)` at independent
closure. Each observation key is `lane:round/call` for exactly one divergent
job. Its value contains the observed `activity` and evidence for every bound
kind. Collect independently for each lane. Use exact strings, arrays and
lowercase SHA-256 hex. A reference to a digest requires retained source bytes.
An unobserved access, unresolved dynamic call, missing artifact or incomplete
trace blocks issuance of the observer record.

## Allowed shapes

`rules` maps zero-based `round/call` strings to objects. Only listing and
line may coexist. The synthetic fixtures in test_environment.py show the
data shapes. Fields outside the described changes remain byte-exact.

Binding reconstructs each foreground list from the sealed source in workspace
order, using the same compiler as the rejection plan. It checks the entire
tree against the pin, including nested entries, parent IDs, argument hashes,
lookup causes and returns. Only a proved short circuit can suppress a command.
For example, in `ls -la /app && file /app/input && python3 -c '...'` a
recorded and bound lookup failure at file with exit 127 leaves no Python
entry. A missing return, unexplained omission or extra entry blocks binding.
The independent driver still calls `env.bind` with the original pin. Do not
trim the source, alter the plan or pass a list to the single-command
`python_source` helper.

* **listing** binds one executed direct long ls, its absolute `directory`
  and `stat` mapping absolute entry paths to recorded [owner, group, time]
  strings. A successful silent chmod can precede ls. A later script and its
  children stay in the tree, and their output must still match. An ambiguous
  listing, unsupported flags or unknown output origin blocks binding.
  Independently stat the same objects with the run's identity map,
  timezone and clock. Supply measured `stat` in that format. Preserve padding,
  permissions, links, size, names, totals and every other byte.
  A missing directory also needs prebound `absent` paths and sealed `mounts`
  (absolute path to input digest or the literal `auxiliary` for a proven
  non-input directory). Supply actual mounted `mounts` and complete `reads`
  mapping every later job to resolved absolute accesses, including failed
  lookups and directory enumeration. Prove unchanged inputs and absence of
  data or control dependencies in the observer plan and trace. Only a listing
  followed directly by a terminal search miss supports omission. A missing
  input or a change in dot entries' modes or aggregate totals still blocks.
* **line** binds the literal shell grouping `prefix` (opening brace then
  newlines) and `suffix` (newline then closing brace). Supply independently
  captured grouped `source` and byte `offset` of the original command. Only
  the unique lookup diagnostic's line number may move.
* **version** binds the true `module`, `release`, loaded `artifact` digest and
  ordered `calls` from an independent API reference. Each has `coordinate`,
  `api`, `args` and `result`. Digest the exact typed arguments and result
  including errors and side effects using the presealed encoding. Include
  repeated calls and attribute accesses. Observe the actual calls and loaded
  artifact separately and provide those same four fields plus the independent
  version query's exact `probe` output and integer zero `status`. A version
  string alone cannot verify compatibility. The static check uses the argv
  of the actual Python entry, including a reachable call after a successful
  prefix. It requires matching counts by job and direct module attribute.
  Multiple interpreters in one job, nested interpreters and indirect or
  unresolved API sources block binding. Version and unordered output must
  each come from an isolated command. The observer must still prove complete,
  ordered runtime coverage, including results.
* **unordered** binds ordered `groups` of [header without LF, element count,
  literal Python set variable] and `effects` from the independent reference.
  Supply independently traced `emitted` groups of [variable, "set", list of
  digests of each complete emitted line including LF] and observed `effects`.
  Prove actual iteration over the designated unordered sets. Each element
  must emit one line. Compare multiplicities within each fixed group.
  Effects map this job and every later job to canonical digests covering
  input dependencies, state changes, control flow, delivery and consumed
  results. Exclude only the unconsumed display permutation. Any ordered
  consumer, change to downstream behavior or unknown dependence blocks.

## Interpretation

The strict parser must still raise CommandUnavailable. The historical audit
must independently validate the entire command tree, original permissions,
exits, continuation, delivery and same-candidate isolated positives before
any mismatching bytes become eligible for review. The report retains
`strict` and the original `history` including its blocked state. Only if every
mismatch has a bound explanation does `state` become `conditional`, with both
digests per item under `classified`. Otherwise it stays `blocked`. Neither
state adds matches, verified rejections, executions or performance samples.
Keep original verdicts and checker outcomes separately. No retroactive
classification of archives without independent advance binding is possible.
