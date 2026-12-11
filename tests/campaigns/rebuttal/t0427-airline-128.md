# T0427 Airline Question 128 Route Delivery Fault Localization

E1's `aimo-airline-departures`, Mode A, the earliest detectable deviation occurs at **Linux control end receiving delivery declaration** under both delay conditions. CLI has returned `complete`, and the collector then reads `.declared-output` from the session working directory, obtaining `FileNotFoundError`. At this point, the collector has not yet packaged the delivery, and the original judgment has not yet received the input for these sessions.

| E1 Condition | Gateway delivery and original judgment passed | Linux Delivered and Passed the Original Judgment | Missing Linux configuration | Missing piece session number (starting from 0) |
| --- | ---: | ---: | --- | --- |
| `none` | 128/128 | 1009/1024 | `128-claude-off-default-terminal-mix` | 1, 4, 12, 14, 30, 36, 50, 52, 65, 66, 73, 81, 91, 100, 121 |
| `uniform` | 128/128 | 1023/1024 | `128-claude-on-default-terminal-mix` | 105 |

Linux each condition has 8 configurations, each running 128 sessions. All delivered Linux answer summaries from both groups are consistent with the gateway. Gateway delivery package is 19,066 bytes, SHA-256 is `a6e76cffb18ec3852335e3b30a62f57576e3188274af9950b79e348f56870b01`. Both sides collection steps and gateway scoring steps return 0, Linux scoring step returns 1. In Linux original judgment statistics, both groups' `first_failed` and `rechecked` are 0. The `sha256`, `first`, and `recheck` of the 16 missing condition records are all empty.

## Linux Delivery and Timeout Records

Two affected configuration model agents each complete 640/640 calls. For each missing component session, the agent also goes through the logic rounds 0–4, issuing four Bash tool calls and a final response. Within each round, the agent sends the same response byte digest to both successful and missing component sessions. `linux-wire-counts.json`'s `missing_model_calls` statistics count the number of rows missing the session-level count field, with the two groups being 15 and 1 respectively. The agent logs five calls per channel.
2. The plan registers `/app/airline_analysis.py` and `/app/results.txt` in round 0. The `tools/linux-ext/terminal_bundles.py` lines 79–83 generate the write statement for the declaration. `tools/linux-ext/bench.py` lines 370–387 first check the CLI exit code and final text, then read the declaration, and finally package the workspace. All 16 exception lines end at line 377. The Bash return content, exit code, and temporary workspace of failed sessions are not included in the archive, making it impossible to determine why the declaration is missing or whether the two target files existed at that time.
3. Both groups have a unit time limit of 7200 seconds, no progress time limit of 1800 seconds. The gateway does not have an independent session time limit, and the effective session time limit on Linux is 7200 seconds. The executed aviation question's original judgment record gives a check time limit of 180 seconds. Both affected Linux guests exited with 0, and the consoles recorded normal shutdowns 35.18 seconds and 52.12 seconds after startup respectively. Host interference is indeed recorded, `none` hit `timing-core-busy` and `host-load1`, `uniform` hit `timing-core-busy`. The external busy percentage of the Linux timing core were 65.06% and 72.02% respectively. These metrics cannot determine the cause of the single path declaration missing.

E6 model-io 128 channel mapping

Compare the `on` and `off` of model-io gateway E6. Verify 5 tasks with 2 repetitions each, totaling 10 pairs, by session number. All 2,560 paths of 20 run groups are completed and delivered, with all 1,280 pairs of answers with the same session number having identical summaries. No E1 delivery missing phenomenon occurred.

The aviation question had two repeated switches with both sides as 128/128 original judgment passes, and the answer summary is the same as E1. The first `on` hit `host-load1`, and the second switch both sides hit `timing-core-busy` and `host-load1`, so neither pair has available speed ratios. All 512 initial original judgments of E6 failed and came from `cancel-async-tasks`, and all 512 paths have delivery and original judgment results.

## Original and Offline Verification

Archive parent directory is `gpusrv62:/data/agent-os-results/`, run prefix is `t0427-656bdf9558-20261210T185223Z-aeb39b6f14`. Unit root directory is composed of `<prefix>-e1-<cell>-r01/E1/<cell>/` or corresponding `e6`, `E6`. E1 unit name is `aimo-airline-departures-A-128-{none,uniform}-1`. The `capture-seal.json` file digest of two E1s are consistent with their respective `phase.json`'s `seal_sha256`. The following paths are relative to the unit root directory.

| Check content | Original |
| --- | --- |
| E1 Gateway Delivery, Initial Verdict, Step-by-Step Exit Code | `raw/pair/data/gateway/capture.json`, `pair/data/gateway/trial.json`, its internal `check_record`, `pair/data/steps.json` |
| E1 Linux Data Collection and Model Invocation | `raw/pair/data/linux/round-1/guest/cells/<configuration>/`'s `raw/<configuration>.json`, `provider.json`, `delay.jsonl`, `linux-wire-counts.json`, `console.log`, and `guest-exit` |
| E1 Linux Original Judgment and Time Limit, Interference | `pair/data/linux/round-1/checks/<configuration>/<id>/check.json`, `pair/data/linux/series.json`, `pair/data/time-limits.json`, `pair/data/timing.json`, `pair/load.json`. Unit and no progress time limit see Lineage index `experiment-results/t0427/t0427-656bdf9558-20261210T185223Z/union/attempts.csv` |
| E6 Sequential Delivery, Original Judgment and Timing Qualification | `raw/<on-or-off>/data/capture.json`, `<on-or-off>/data/trial.json`, `<on-or-off>/load.json` and unit `result.json` |

Offline function verification uses the collection tool to submit `eb39b6f14147f8e50d75c7d3d1733724f56f38dc`'s `q1.grading`. Under two conditions, respectively take the 0th successful session of the affected configuration, recalculate the digest from the stored delivery bytes, and use `outcome` to read back the original judgment, both passing 4 items. Then take `none`'s 1st and `uniform`'s 105th, provide the empty delivery corresponding to the stored record to `assess`, and intercept the scoring record in memory. The two records match field by field, and the original judgment entry call counts are both 0. The verification only involves stored data and scoring functions.
