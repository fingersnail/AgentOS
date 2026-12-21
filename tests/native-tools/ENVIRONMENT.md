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
`observer_run`, `timed: false` and `observations`. Use `fingerprint(measurements)` at independent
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

## Minimum normalized observations

The following field lists describe JSON objects. Use JSON integers, never
booleans for numbers. Paths are canonical absolute names. H denotes lowercase
SHA-256 hex. Hash literal UTF-8 bytes for commands and output. Use
registration.fingerprint for structured values including event lists.
An activity is a distinct nonempty ID from the isolated capture, disjoint
from every original and positive control. Retain the activity-to-PID mapping
and full raw frames. A stream is {count, truncated:false, events:[...]}.
Validate sequence, begin/end, byte counts, seal and all raw associations
before normalization (q1.native_observation.dispatches and language_frames).
Reject data loss, unknown frames or unsupported conversions. Never fill
gaps with static inference, another run or the candidate's displayed answer.

Each observation contains the original activity and one object per bound
kind. Only the observer produces these objects. The pre-run policy binds the
observer code, its independent references, probe sources and expected scope.
Keep diagnostic activity outside all timed trials. Recompute pins from
independent archives and supply them to audit. Pin equality alone cannot
authenticate a self-reported result.

### line

The original literal rule {prefix,suffix} and observation {source,offset}
still require the exact brace-wrapped source and its UTF-8 offset. Never
reconstruct braces for a virtual group.

For a virtual group bind {kind:"virtual", entry:"Script::bash_group",
command_sha256, first, bridge, parser}. Pin the first line and digests of the
actual bridge and parser source from the candidate build. The command hash
covers the original source, including all whitespace. The proof contains
{elf_sha256, bridge, parser, probes}. Use the same image. Record these four
separate diagnostic invocations in order.

| entry | source | initial line |
|---|---|---|
| Script::new | original | 1 |
| Script::new | LF then original | 1 |
| Script::bash_group | original | bound first |
| Script::bash_group | LF then original | bound first |

Every probe contains {entry, source, offset:0, first, line, activity,
tree_sha256, status, output_sha256}. Capture the actual parser input, byte
offset, start and fault line. Use the full original enter/return tree digest
and outer exit, including a continued shell. Compare the probe's complete
output digest after accounting for any separately proven listing. Only the
unique lookup diagnostic's decimal line field may move. The candidate must
match the unshifted group. Multiline originals are out of scope.

### listing

Bind {directory,stat}. The keys of stat are the exact absolute paths shown,
each mapped to the historical [owner, group, formatted time] strings. For
directory listings exclude only independently proven absent entries. The
proof contains {activity, argv_sha256, stat, files}. Bind to the actual ls
entry's argument hash. Measure the same three fields independently at the
correct workspace phase. Files maps each listed regular file to
{sha256,size,mode} from the independent snapshot. Mode is an integer with
no type bits. Each file's digest, length and effective mode, including
preceding chmod, must match the sealed input. Unsupported operands, repeated
entries and unaccounted bytes block review.

A directory requires a complete long enumeration including dot and parent.
Add reference, accounting and effects to the rule. Add snapshot and effects
to the proof. Without this prebinding directory changes stay blocked. For
omissions, add absent (absolute auxiliary directories) and mounts (original
input digest map plus those directories mapped to "auxiliary") to the rule.
A missing task path or ancestor is never exempt. Only a listing immediately
followed by the terminal lookup miss supports omissions.

Reference and snapshot have the same format.

* source_sha256 identifies the independently sealed mount source. block_unit
  and total_unit are positive byte counts. Bind the expected native values of
  these three fields in accounting. Recompute each total by rounding up the
  sum of stat blocks times block_unit divided by total_unit.
* mounts maps all task directories to modes, all input files to
  {sha256,size,mode}, and the historical auxiliary directories to their
  measured modes. Retain the full mount receipt, resolving aliases.
* enumeration lists the absolute paths actually enumerated once each,
  including the resolved dot and parent. entries maps exactly those paths to
  {mode,links,size,blocks,uid,gid,owner,group,time}. Compare these fields
  against the historical or current bytes separately. Only dot and parent can
  change link count or size. Keep the original ordering and column widths.

Parent mode changes, including 02775 to 00755, require the exact integer
pair in rule.parent {before,after} and separate identity records under
rule.identity and proof.identity. Each is {uid,gid,groups,umask,acl:false,
capabilities:[],access,file_gid,dir_gid,file_mode,dir_mode}. Use effective
IDs, supplementary groups, measured rwx bits (0–7) and independent
inheritance probes for regular files and directories under the original
umask. Bind numeric identities in one proven domain. Reject unresolved ID
translations. Only removal of group write or setgid on a non-input parent
may qualify. Verify actual effective access, inherited group and masks.
Creation or renaming in that parent and dependencies on its attributes
block review. The parent modes and child setgid behavior remain distinct.
This finding is specific to operations in the recorded task.

### version

The rule contains {module,release,artifact,reference_release,
reference_artifact,reference_run,calls}. Bind the true release and artifact
H of the native implementation and of the independent fixed reference. The
original query must report reference_release. Freeze the full reference
stream calls. Each event contains the following fields.

* ordinal is zero-based in execution order, excluding the separately
  verified version query. coordinate is the job key. site is
  [Python line starting at 1, UTF-8 column starting at 0] of the attribute
  expression. Resolve from the sealed script and actual dispatch. api names
  the attribute, including shape, reshape, sum and ogrid.getitem for indexed
  ogrid. Include each repeated execution of a site.
* receiver is null for module attributes or a typed array or OGridClass.
  args lists typed positional arguments. kwargs maps names to typed values.
  outcome is return or raise. value is a typed result or exception.
* Encode scalars as {type,sha256} for NoneType, bool, int, float, str, bytes,
  slice and OGridClass. Encode tuple/list as {type,items} recursively,
  exceptions as {type:"exception",class,sha256}, and arrays or NumPy
  scalars as {type:"ndarray" or "scalar",dtype,shape,sha256}. Use explicit
  endian dtype strings such as "<i8" and "|b1", dimensions as integers and
  [] for scalar shape. Hash the exact payload in the agreed reference
  encoding. Use the same canonical bytes on both sides, including array
  element order. A script hash or output digest cannot substitute for values.

The proof contains {loads, probe, status:0, calls}. Probe is the complete
independent version output, including LF. Loads maps every covered job,
including the query, to {activity,call_sha256,tree_sha256,module,release,
artifact}. Verify the actual module loaded for each activity. The observed
stream calls contains {activity,call} with the same event shape as the
reference. Identity, order, multiplicity, exceptions, values and types
must all agree. Static site coverage is a lower bound. A fixed reference
must independently cover loops, not just one event per site.

### unordered

Bind {groups,effects}. Each group is [fixed header without LF, printed line
count, literal set variable]. The proof contains {activity,call_sha256,
tree_sha256,iterations,effects}. The iterations stream has one record per
group with {name,type:"set",definition,loop,object,iterated,visits}.
Definition is the set literal's site and loop is the consuming for statement
site. Both use the same positions as version. Object and iterated are
independently traced creation and traversal IDs. They must agree within the
group and be distinct across groups. The visits stream contains {member,
lines}. Member is the fingerprint of the literal element in JSON form.
Lines lists each emitted line H including LF, possibly empty. Include visits
that emit nothing. The checker resolves direct loops and literal group lists
passed into a function, checks complete membership, and compares the
displayed multiset with duplicates inside each original group.

### Shared dependency proof

For directory and unordered, rule.effects maps the producer and every later
job key to the fingerprint of its independent reference record. The measured
effects map contains the actual records. Bind these before dispatch. Include
all commands and image calls, even if their access lists are empty.

* call_sha256 is the pinned call ID digest. tree_sha256 is the fingerprint
  of the complete job events. delivery_sha256 is the bound delivery digest.
* control_sha256, writes_sha256 and consumed_sha256 cover full control flow,
  workspace deltas and consumed values, in order. Only unconsumed display
  differences may be excluded. Require display_consumed:false.
* accesses is a complete ordered stream of {op,path,status}, including
  failed lookups. Use resolved paths and nonnegative status (0 for success).
  Ops are traverse, enumerate, read, stat, exec, create, write, remove,
  chmod, rename-from and rename-to. Include the producing enumeration once.
  Its individual stat facts are covered in the snapshot. Do not exclude any
  access outside that enumeration. No omitted path may be accessed and no
  later operation may depend on the changed directory facts.

## Interpretation

Keep the blocked strict and historical outcomes, byte digests, original
grade, execution counts and timing separate. Every mismatch must match a
precommitted rule after verifying the entire rejection tree, permissions,
continuations, delivery and same-image isolated positives. Otherwise audit
returns blocked. Conditional is an environment finding only. Neither result
adds executions, verified rejections, matches, scores or performance samples.
Old captures lacking advance evidence cannot be admitted retrospectively.
