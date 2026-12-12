# T0427 E3 Linux guest memory

The seven failed arms in `t0427-c9ce0c0-20261211T084332Z` each have a guest-wide OOM selection followed by a matching kernel kill. Each guest had 8 vCPUs and 32,768 MiB. All seven workload cgroups reported zero remaining PIDs and `populated_after_exit=false`.

## Registered work and observed overlap

Each column uses one byte-identical plan across the four Linux peers. The plan hashes, in column order, begin with `8d8149ba4d9b`, `a0e0382dfa38` and `c6c6ca7e88b1`. They schedule 720, 1,234 and 7,200 turns. The complete journals contain 130, 223 and 1,300 distinct owners with a turn. A cell gives **completed turns / peak entered but unfinished turns / sampled peak tree PSS in GiB**.

| Deployment | 1,000 identities | 1,723 identities | 10,000 identities |
|---|---:|---:|---:|
| Codex | 720 / 87 / 2.80 | 1,234 / 146 / 4.70 | 86 / 1,090 / 16.88 |
| Claude | 720 / 88 / 6.91 | 1,234 / 154 / 11.56 | 272 / 1,169 / 30.08 |
| dsh | 720 / 100 / 26.07 | 0 / 171 / 28.09 | 0 / 1,000 / 28.16 |
| asyncio | 720 / 90 / 0.62 | 1,234 / 154 / 1.01 | 7,200 / 969 / 5.26 |

Overlap uses the child-entry timestamp in `wakes.jsonl` through the matching `finished.jsonl` timestamp. A turn can still owe a recorded tool timer after the CLI exits. Missing completions remain open through the last observation in an interrupted run. The historical journals provide turn overlap. The kernel task table provides a separate observation of live processes. The asyncio deployment executes the registered arrivals with its own worker implementation.

## First confirmed global OOM in each original failed arm

The table gives the number of processes and summed anonymous RSS for the indicated kernel command names. dsh's registered Node executable appears as `MainThread`. The Codex sandbox and other helpers are included in the total task count. Anonymous RSS can count shared copy-on-write pages more than once. The guest-tree PSS peak comes from independent periodic samples and can miss a short peak.

| Original cell | Entered / completed | Tasks in dump | Stock command, PIDs / GiB | `python3`, PIDs / GiB |
|---|---:|---:|---:|---:|
| 1723-dsh r02 | 171 / 0 | 178 | 171 / 28.16 | 5 / 0.09 |
| 10000-dsh r01 | 1,000 / 0 | 1,032 | 784 / 25.12 | 246 / 3.02 |
| 10000-claude r01 | 1,169 / 272 | 673 | 466 / 28.21 | 187 / 2.20 |
| 10000-codex r02 | 1,153 / 86 | 2,121 | 1,280 / 22.63 | 334 / 2.94 |
| n10000-x1-claude-1 r01 | 1,000 / 2 | 949 | 491 / 24.61 | 453 / 5.43 |
| n10000-x1-claude-2 r01 | 2,100 / 129 | 968 | 489 / 24.56 | 476 / 5.33 |
| n10000-x1-codex-2 r01 | 1,409 / 0 | 1,520 | 1,408 / 22.62 | 97 / 1.49 |

The two seed-2 10,000 cells use `ee9bc5358cb8` and schedule 3,600 turns. The corresponding 1,000-identity seed-2 cells both completed 360 turns, with peak entered counts of 150 for Claude and 148 for Codex. Across all seven dumps, the largest single `python3` anonymous RSS was 93.6 MiB. The name covers the dispatcher, samplers, effect workers and pre-exec launchers. Historical receipts do not identify each Python process by role.

## Replay and measurement

The dispatcher releases each turn at its registered time, waits for its causal source, then acquires the owner's session lock. It launches one stock command for that turn, waits for exit and accounts for outstanding tool timers before releasing the owner. It keeps session state between turns. The outer process-tree sampler builds a fresh PID list per sample. The model proxy retains request and response records until export.

Previously every turn started a fresh Python interpreter, imported the replay module, set the lane's file limits, printed one timestamp, then executed the stock client in the same PID. The dispatcher retained a stdout pipe and reader for each client and copied its output through 64 KiB reads. Commit `4064383` replaces the pre-exec interpreter with a native entry point, ships it with the guest adapter, and routes client stdout directly to the turn file. The entry point restores the lane limits and sends its monotonic timestamp before exec. Replacing stdout closes the handshake pipe. A streaming journal pairs each observed subprocess handle with its PID and reap status, including cancellation.

## Repaired Linux arms

Both verification arms reuse the original trace bytes, stock binaries, kernel, initrd, runtime image, eight assigned vCPUs, 32,768 MiB and 7,200-second timeout. The dispatcher uses the registered release times and owner locks throughout. The 1723-dsh archive predates file-limit reporting. Its repaired receipt records soft/hard limits of 1,024/4,096 per client and 1,048,576/1,048,576 for the collector.

The 1723-dsh rerun again reached 171 entered turns, with zero completions. The first OOM table shows 171 Node processes with 28.12 GiB of anonymous RSS and five Python processes with 0.09 GiB. Sampled peak tree PSS was 28.25 GiB. The dispatcher observed a spawn and reap for each of the 171 client PIDs, and the workload cgroup was empty on exit.

The n10000-x1-claude-1 rerun matched both recorded file limits as well. Its first OOM table shows **six Python processes with 0.18 GiB** and **568 Claude processes with 30.01 GiB**, versus 453 / 5.43 GiB and 491 / 24.61 GiB respectively in the original. The repaired tree reached 30.43 GiB sampled PSS. It recorded 900 turn entries and 273 completions out of 7,200 planned turns. The dispatcher observed 1,200 spawns, at most 900 outstanding handles and 1,200 reaps. A spawn can precede consumption of the entry timestamp, and a reap can precede validation and final completion. The cgroup was empty on exit. All observed wakes in both repaired arms matched their registered owner and trigger, with zero duplicates.

Replacing the Python launcher and eliminating stdout forwarding reduced the Python footprint in the Claude dump. Live stock clients still exhausted the registered 32 GiB guest in both repaired arms. These measurements support a capacity finding for those two trace/deployment pairs. The other five original OOMs have historical evidence only. The number of clients changes during each capture, so each first-OOM snapshot describes a distinct population at saturation.

## Receipts and reproduction

The original archives on `gpusrv62` use `/data/agent-os-results/t0427-c9ce0c0-20261211T084332Z-e3-<cell>-<attempt>/E3/<cell>/<side>`. The separate verification archive is `/data/agent-os-results/t0427-e3-replay-4064383-20261212T045758Z`. Its `verification.json` checks the original digests, inputs, deployment and final state. Its `comparison.csv` includes all 18 original arms examined and both reruns. Copies of the compact receipts are in the lineage's T0427 index under `verification/t0427-e3-replay-4064383-20261212T045758Z`.

To reproduce a row, use the arm directory and paired trace path recorded in its analysis JSON. The reader checks the plan hash, sealed artifact hashes where present, and the kernel's match between global OOM selection and victim PID/UID.

```sh
PYTHONPATH=tests python3 tests/campaigns/rebuttal/e3_memory.py "$arm" "$plan"
```
