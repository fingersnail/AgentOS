# Native tool inventory

This is a static porting inventory. The unit of evidence is a registered CSV row,
round ordinal, operation index, command family and call chain. Counts below describe
the frozen 36-task registration. No trace, answer, program, path from an assignment,
recording ID, fixture digest or per-task mapping belongs in this tree.

## Reproduce in place

Use Python 3.10+ with the two parser packages in `requirements.txt`. On the
authorized results machine use a new mode 0700 directory under the approved
scratch root for HOME, TMPDIR, pip cache, dependencies and reports. Keep the
registration read-only. From the checkout with those variables set, run

```sh
umask 077
python3 -B -m pip install --no-cache-dir --target "$SCRATCH/libs" -r tests/native-tools/requirements.txt
PYTHONPATH="$SCRATCH/libs" python3 -B tests/native-tools/inventory.py "$REGISTRATION" --out "$SCRATCH/inventory.json"
python3 -B tests/native-tools/surface.py --summary
python3 -B tests/native-tools/surface.py > "$SCRATCH/sources.json"
```

The first script can also be streamed over stdin to the results machine. Use a
fresh output path. The private JSON identifies every row by `line` (header = 1),
`turns[].ordinal`, ordered `operations[]`, argument keys, `route` and nested
`dependencies[]` with `tool`, `family`, `via` and `status`. `requested` preserves the
original command dependencies on denied and substituted calls.
`linux_comparison` is the comparison program's import surface. Keep even these
redacted indices private. The second script uses public tracked files only. It
lists Rust CallSpec names and parameters, Linux devices, package entry points
and literal ownership candidates from `fn owns`, experiment sources,
candidate token lines and Python launch sites, including unresolved argv heads.
Mentions can include comments, function names and inactive branches. They are
review pointers, never measured command counts. Scan on a clean checkout to
reproduce the public surface for a particular revision.

The scanner matches the registered A manifest bytes, follows `blobs/<script>`,
checks the script blob and canonical logical sequence, joins B through its A
parent and `script_sha256` and validates each step's ordinal, logical digest and
single executable operation. The reconstructed B manifest including `native_steps`
must match its own digest. A mismatch aborts. `original_locations` alone cannot
identify B. Script parsing never runs a command from the registration.

| Mode | Bundles | Rounds | Ordinary shell exec | Program stream exec | Denied exec | Other shell adapters | Delivery | Message / complete |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| A | 36 | 303 | 253 | 0 | 5 | 14 | 19 | 48 / 36 |
| B | 20 | 107 | 58 | 25 | 0 | 4 | 19 | 2 / 20 |

Of B, **2** use streams for all executable work, **14** mix shell and streams,
**4** only use shell. Of the 25 stream steps, 18 use declared I/O and 7 use a
single output. Two B bundles carry an algorithm change flag. These replacements
provide evidence for the registered programs only. Generic tool coverage must
be earned separately. These source counts describe the original adapter.
The native gateway uses session controls for eight input/wait calls, a metadata
tool for two image views and file_write for eight snapshot writes. The original
adapter's redirected printf is a comparison dependency for those writes.
See [the trigger index](FINAL.md) for the active lowering at each coordinate.
The five denied requests are retained for diagnostics. A printed denial earns
no execution credit.

## Commands to exercise

The table groups positional operands by meaning. The private index preserves
order, flag spellings, multiplicity, redirections and nesting. "Candidate"
means an existing native subset in `tools/native/core/src/{commands,shell}.rs`
at the inventory baseline `8ddb743`. Subsequent changes through `ce57a52` add
candidates for cp, mv, rm, touch, find, tree, source, command, which, umask, date,
set and view_image. Every unverified family remains pending. A native
subset cannot certify a whole interpreter or the tools it calls.

| Family | Required semantics and dependencies | Baseline |
| --- | --- | --- |
| bash, shell script, dot / source | quoted and expanded arguments, variables, assignment, environment and cwd, positional parameters, globbing, stdin, here documents, pipelines, command substitution, lists, background PID, redirects, conditionals, loops, file tests, exit status, `set -e` and `-euo pipefail` | sh/bash, cd, export, unset, test, exit, pipes and redirects have candidates. Remaining syntax and nested commands pending |
| echo, printf, cat | `-e`, escapes, formatted output and append, `-A`, `-n`, binary concatenation, stdin and file errors | candidate, verify byte and error parity |
| ls, mkdir, chmod, file | `-l`, `-la`, `-p`, numeric and executable modes, identify file type | candidate, including permission checks |
| cp, mv, rm, touch | copy, rename, `-f` and `-rf`, create and timestamp | pending |
| find, tree, which, command | `-maxdepth -type -name -path -size -perm -not -o -print`, `tree -F` and version, PATH lookup and `command -v` for sqlite3, python3, tree, vim and nvim | pending |
| head, tail, wc, sort, tr, diff | `head -c` and `-N`, `tail -N`, `wc -c/-l`, collation, translate, unified `-u` diff and nonzero status | pending |
| grep, rg, sed | `grep -E/-h/-n/-v`, `rg -n`, range print `-n`, substitution and `-i` including build rules | pending |
| ps, sleep, kill, wait, date | `ps -ef`, elapsed time, `-INT`, child status and signal handling, time formatting | pending |
| vim, nvim | `vim -Nu NONE -n -es -S/-c`, sourcing and editing persisted buffers, Ex expressions, both version probes | pending |
| python, python3, pip | file, stdin, `-c`, `-B`, `-m py_compile`, version, `pip install pandas`, imports below, dynamic modules, child execution | pending |
| jq, gzip, sqlite3 | filters and `--indent`, `-d`, SQL queries and file state, shell and read directives when present | pending |
| make, gfortran, generated executable | clean and default targets, recipe expansion, edited compiler, `-I. -O2 -fopenmp -c`, `-o` link, OpenMP runtime, execution of output | pending. Compiler placeholder before sed is not the invoked compiler |
| coqc | compile .v source, proof checking and artifacts | pending |
| write_file, write_stdin, view_image | workspace changes or adapter printf, persistent foreground process, signal/input/wait and image decoding | workspace primitives exist. Session and image behavior pending |
| declare_delivery, complete, message | path declarations and completion protocol, final bytes and modes | work.declare_delivery exists. Check final output with the original verifier |

Python dependencies found on the scanned command paths include PIL, numpy, pandas,
pyarrow and pyarrow.parquet, cvxpy, duckdb, jsonschema, rdflib and sqlite3.
Library closure includes __future__, asyncio, base64, binascii, collections and
collections.abc, concurrent.futures, csv, datetime, decimal, fractions, functools,
hashlib, heapq, inspect, itertools, json, math, os, pathlib, py_compile, random,
re, shutil, signal, struct, sys, time and typing. Comparator-only additions include
contextlib, gzip and io. Imports in dormant workspace sources (e.g. torch, chess)
need reachability evidence. A Python implementation of another language in a
workload still needs Python. There is no credit for producing its final answer.

Bash AST traversal includes pipeline members, nested substitutions, literal
interpreters, generated heredoc files, wrappers and find actions. Python AST
traversal includes local imports and literal child processes. Make recipes are
a conservative union across targets, including clean. These are static edges.
After following literal build edits there are **31 unresolved edges** on the
selected routes, counting repetitions across both modes. They are 22 Vim
source targets, 3 Vim expressions, 4 edited sources and 2 invocations of a
generated binary. An additional dynamic edge in the Linux comparator is separate.
The scanner cannot resolve arbitrary reflection, evaluated strings, runtime
file mutations, condition outcomes, native extension internals, indirect function
calls, installed package closure or all shell expansions. Treat unknowns and
unobserved programs as open work until guest evidence resolves them.

## Additional formal surfaces

Use `tests/experiments/plan.py`, `tests/experiments/register/E*.json` and
`tests/campaigns/rebuttal/schedule.py` together. Source references below are
relative to `tests/` unless indicated. Keep the original plan and budgets.

| Experiment | In-guest semantics and extra dependencies | Separate baseline, driver or checker |
| --- | --- | --- |
| E0 | missing file, command and interface recovery. Reopened shell script uses arithmetic and printf. Waiting and population do not add a task CLI | `q1_motivation.py`, `baselines/q4.py`, `baselines/q1_cli.py` use bwrap, Python isolated mode, /bin/sh, codex exec --json, claude, optional Node, relay and strace |
| E1 | inventory above. `q1/bundle_task.py`, `bundle_gateway.py`, `reference_shell.py`, `recorded_*.py` under q1 add bash -s, exec, declare, compgen, shopt, set, cd, source, rm, unset, printf, session Python, listing -B -c, cat -A, busybox awk, SQL and preview adapters | `q1/stage_terminal.py` stages. `tools/linux-ext/terminal_bundles.py` from root handles the Linux comparison |
| E2 | `q1/record_trial.py` and `quality_trial.py` consume existing trials. No independent E2 register. `guest-probes/workloads/terminal` adds Python -B -S -c, busybox grep -Fq, stat -c %s/%a, test ! -x, chmod, mkdir -p, PATH, script execution, missing shebang and file editing | `campaigns/rebuttal/{quality_check,checker_vm}.py`, `q1/grade_pool.py` and root `tools/linux-ext/terminal_grade.py` run the original verifier separately. Unavailable private scripts stay unresolved |
| E3 | `q1/trace_model.py` covers Bash, exec_command, shell_command, shell and write_stdin. Recorded effects and delays do not prove tool execution | `baselines/trace_cli*.py`, Python effect helper, asyncio, codex, claude and Node peers are baseline work |
| E4 | `benchmarks/subscription_order.py`, `d68/run.py` test subscription order and graph scheduling using stream and activity controls | graph driver, no additional terminal port |
| E5 | wake, sleeping memory, call, edit, missing dependency retry and throughput primitives | `baselines/{e5,q3,q4}.py` Python, eventfd, socket, CLI waiting and Linux restart |
| E6 | index and context switches, E1 model I/O and native A/B comparison, E5 environment retry. `campaigns/t0365/overlap/functional.py` exercises original trace overlap | reuse shared calls, no double counting of E1 or E5 |

`surface.py` enumerates stream.*, env.*, display/progress publication,
work.compute/run_file/declare_delivery/buffer/save, file_list/read/search/write/edit/bind,
shell_run/output/cancel, linux.run/output/result/import/mount_tools/deny_path,
Linux device entries and any new literal CallSpec. Tool exposure is distinct
from execution. Linux entry, mounting and the old shell route must be unavailable
in strict native tests. QEMU, VM placement, image packaging, traffic relays,
profiling, Python orchestration, verifier Python/pytest and /verify commands
are outside the guest tool numerator. Dynamic host launch heads in the source
index require inspection at the indicated file and line before reclassification.
