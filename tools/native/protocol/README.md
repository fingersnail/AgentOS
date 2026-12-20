# Native package capabilities

An invocation receives a borrowed `Context`. The v1 byte adapter cannot
construct workspace capabilities. A package with only a clock keeps its
existing input, output and instruction limits.

## Writing more than the resident window

The workspace owner may authorize up to `WORKSPACE_BYTES` (16 MiB of
logical files across the workspace). `timer.workspace_bytes()` is an
upper bound. A smaller directory policy or concurrent reservation may
still prevent a write. It never grants access to a path. Keep the
2 MiB standalone request budget and resident window, per-file limits,
stream limits, and allocation limits separate. The core in-memory
workspace also counts up to 16 MiB without a clock. This does not grant
external storage, scheduling or access to a live view. Count the final
bytes of a replaced file once.

Obtain `ctx.timer.and_then(Timer::file_output)` once per invocation. If it
is absent, keep the ordinary bounded `NativeResponse`. When present, close
or evict complete regular files by moving their bytes to
`output.stage(absolute_path, mode, bytes)?`. Keep the returned `Rc<dyn Pages>`
for local reads using `size` and `read_exact_at`. Charge every resident buffer
against the same window, including bytes paged back in. The workspace owns
the private backing and checks live directory permissions and total usage.

Each staged name is pending until the invocation returns. Omit it from
`NativeResponse.writes`. To replace or withdraw a pending file call
`output.discard(absolute_path)?` first. Propagate errors. The bridge
publishes a validated set together on success. Cancellation, a failed
stage, validation failure or a nonzero exit discards that set. A token
cannot be reused by a later invocation. The initial bridge supports
new regular files in existing writable local directories. Keep edits to
existing files or directory changes on the bounded path. Do not mix them
with a staged set.

## Scheduling

`timer.execution_deadline_ns()` is an optional trusted bound in the same time domain
as `timer.now_ns()`. A timer without a deadline cannot extend the local
instruction budget. Check `(ctx.cancelled)()` and the deadline regularly,
including across long builtins. At a scheduling boundary, call
`timer.yield_now()` outside locks. The same stack resumes at the next
instruction. Recheck cancellation and expiry before continuing. Yielding
does not restart the command, reset memory limits or extend its lifetime.
The original `deadline_ns()` spelling reads the same bound from the
runtime. The interpreter's 10,000,000-step ceiling applies to the entire
scheduled execution, including all resumptions. An earlier deadline,
cancellation or a smaller independent guard can terminate it sooner.
