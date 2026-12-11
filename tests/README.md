# Functional tests

Run `scripts/check.sh` for the host, kernel, QEMU and UEFI regression suite. Run `node tests/run-scenarios.mjs --list-all` to see the scenario selectors. Individual scenarios may require additional fixtures or external services.

| Command | Pass condition | Source |
| --- | --- | --- |
| `node tests/run-scenarios.mjs activity-1t` | Host 1 thread. Check for loop detection rejection, direction interruption, borrow release and activity end, same priority FIFO. | [Implementation · components/activity][src0] |
| `node tests/run-scenarios.mjs activity-2t` | Host 2 threads. Check for loop formation rejection, directional interruption, borrowing release and activity end, same priority FIFO. | [Implementation · components/activity][src0] |
| `node tests/run-scenarios.mjs activity-4t` | Host 4 threads. Check for loop formation rejection, directed interruption, borrowing release and activity end, same priority FIFO. | [Implementation · components/activity][src0] |
| `node tests/run-scenarios.mjs activity-8t` | Host has 8 threads. Check for loop formation rejection, directed interruption, borrowing release and activity end, same priority FIFO. | [Implementation · components/activity][src0] |
| `node tests/run-scenarios.mjs activity-wait-target` | Host. Can write borrow release to wake up only the corresponding object's waiters, directed interrupt to remove only the specified activity's dependencies, save position can continue and re-register. | [Implementation · tests/scenarios/activity-wait-target.mjs][src1] |
| `node tests/run-scenarios.mjs agent-wake-1000` | Deliver merged events to subscribed agents among 1000 dormant agents. Verify by ID for evict and retrieve, precise wake up, delay and memory resident. | [Implementation · tests/scenarios/agent-wake-1000.mjs][src2] |
| `node tests/run-scenarios.mjs arp` | virtio network card received non-zero unicast MAC gateway, hardware interrupt count is greater than zero. | [Implementation · tests/scenarios/arp.mjs][src3] |
| `node tests/run-scenarios.mjs boot` | The core allocates two pages of physical memory, writes and reads back two bytes across the page, and the serial port outputs `boot: ok`. | [Implementation · tests/scenarios/boot.mjs][src4] |
| `node tests/run-scenarios.mjs commit-notifications` | Four Agents mutually subscribe to each other's object updates, each submitting three times. Upon receiving, immediately read back the author and round according to the notification version, verify 12 submissions, delivering once to each of the three peers, totaling 36 times. | [Implementation · tests/scenarios/commit-notifications.mjs][src5] |
| `node tests/run-scenarios.mjs context-append` | Open segment append 1,000 text fragments, byte-by-byte verification with the stored content of a single append of the same text, report append time (ns) sequentially. The incremental row count of the old kernel volume is listed as `context bytes`. Smoke test can set AGENT_OS_INCREMENTAL_ROWS=9. | [Implementation · tests/scenarios/context-append.mjs][src6] |
| `node tests/run-scenarios.mjs context-organize` | Model summary reduces the number of segments and bytes. The stable prefix remains the same, and the original user message can still be read out by hash. | [Implementation · tests/scenarios/context-organize.mjs][src7] |
| `node tests/run-scenarios.mjs context-paged` | Host. 66 historical fragments with output tail of 67 fragments, 665 bytes. No block read at query end, cross-page view reads description page on demand, rollback and derivation retain correct offset. | [Implementation · tests/scenarios/context-paged.mjs][src8] |
| `node tests/run-scenarios.mjs context-shared-prefix` | QEMU. Four contexts each write 50 rounds of history, verifying common prefixes round by round. The 32,000-byte prefix stored in the serial report has only one copy. | [Implementation · tests/scenarios/context-shared-prefix.mjs][src9] |
| `node tests/run-scenarios.mjs d52-all` | All eight pages have been modified; verify the content against the release metrics. | [Implementation · tests/d52][src10] |
| `node tests/run-scenarios.mjs d52-boundary` | Continuously cross 16 fragments boundaries, collect the time taken for each cross boundary and the actual number of times returning to runtime. | [Implementation · tests/d52][src10] |
| `node tests/run-scenarios.mjs d52-dispatch` | Verify the readiness order for claiming, with eight cores competing for the same activity and only one claim succeeds. Linux threads switch between two affinity masks and verify the actual executing core. | [Implementation · tests/d52][src10] |
| `node tests/run-scenarios.mjs d52-fault-race` | Four threads write to the same page and adjacent pages on four cores simultaneously, check each thread's data, and require positive witness after the mapped page page fault and continue execution. | [Implementation · tests/d52][src10] |
| `node tests/run-scenarios.mjs d52-file-tools` | Ten calls cover writing, reading, repeated or missing matches, successful replacement, and clearing. Check status, content, errors, exit codes, and truncation bit sequentially, record the time taken, number of processes, activities, and object allocations for each file call. | [Implementation · tests/d52][src10] |
| `node tests/run-scenarios.mjs d52-first-gib` | Simultaneously retain 64 anonymous mappings of 16 MiB, first filling 1 GiB and verifying each page, reporting time taken, page faults, and invalidations of new mappings and NMI. | [Implementation · tests/d52][src10] |
| `node tests/run-scenarios.mjs d52-gateway-idle` | After the gateway is ready, parse the forwarding port first, then wait for 60 seconds. The first request reads the homepage, which must return HTTP 200 and have `<textarea` in the body. Record request latency, main loop, carrier switch, and octa-core shutdown ratio, and end the gateway with `quit`. | [Implementation · tests/d52][src10] |
| `node tests/run-scenarios.mjs d52-half` | Convert the 8-page split page to 4 pages, verify the content, and collect the same group version release metrics. | [Implementation · tests/d52][src10] |
| `node tests/run-scenarios.mjs d52-indexed` | Write three pages with the register as offset, compare the result byte by byte and check three counters. | [Implementation · tests/d52][src10] |
| `node tests/run-scenarios.mjs d52-interface` | The program stream calls an interface implemented by another program stream 16 times, matching the call and return timestamps. | [Implementation · tests/d52][src10] |
| `node tests/run-scenarios.mjs d52-mapping-change` | Verify that another core in the same process immediately sees the results of munmap and mprotect. | [Implementation · tests/d52][src10] |
| `node tests/run-scenarios.mjs d52-one` | Modify one page in the eight-page object, verify all content, and record the version metadata bytes and dirty page count for this release. | [Implementation · tests/d52][src10] |
| `node tests/run-scenarios.mjs d52-pcid` | Two processes alternate running on the same core, writing different content to the same address, always reading their own data. | [Implementation · tests/d52][src10] |
| `node tests/run-scenarios.mjs d52-reader-writer` | When a writer is interrupted by a timer, a reader on another core still sees the published version, and after crossing the boundary, re-enters and sees the new version. | [Implementation · tests/d52][src10] |
| `node tests/run-scenarios.mjs d52-same-page` | Write the same fragment four times on the same page, verify all bytes, record the storage exit, copied bytes, and written page count. | [Implementation · tests/d52][src10] |
| `node tests/run-scenarios.mjs d52-shared-read` | Two executors hold the same read-only lease for the same area at the same time, both can obtain the same version and same content. | [Implementation · tests/d52][src10] |
| `node tests/run-scenarios.mjs d52-stack` | The same slot dispatches two carriers sequentially, the first one rewrites x87, SSE, and MXCSR, the second one verifies the initial value. QMP checks both ends of the stack are mappable, and adjacent guard pages are not mapped. | [Implementation · tests/d52][src10] |
| `node tests/run-scenarios.mjs d52-two-pages` | Alternate writing two pages, verify the final coverage order and three counts. | [Implementation · tests/d52][src10] |
| `node tests/run-scenarios.mjs d52-wake-chain` | 12 waiting activities are awakened one by one, and the carrier enters on its own after the first signal. | [Implementation · tests/d52][src10] |
| `node tests/run-scenarios.mjs d52-wake-child` | End 12 sub-activities, with the activity component automatically dispatching each waiting parent activity. | [Implementation · tests/d52][src10] |
| `node tests/run-scenarios.mjs d52-wake-subscription` | Publish matching events for each subscription, waiting for 12 activities to automatically re-enter. | [Implementation · tests/d52][src10] |
| `node tests/run-scenarios.mjs d52-writer-fifo` | Writers compete for the same area, later arrivals register and wait, leaving the ready queue, and the final byte verification order is determined by the two updates. | [Implementation · tests/d52][src10] |
| `node tests/run-scenarios.mjs d53-busy-cli` | Eight cores maintain runnable load, completing eight short commands in the full gateway. Pair submission, entry, and assignment to cores based on request identifier, reporting time and distribution. | [Implementation · tests/host/agents/worker-toolbox.mjs][src11] |
| `node tests/run-scenarios.mjs d53-busy-dispatch` | When eight cores have work, submit 32 movable carriers, record the entry count per core and the delay each time. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-busy-tool` | When 32 real tool calls with activity identity are submitted when all 8 cores are busy, check request identifier, entry count, core distribution, and p99. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-gateway-delivery` | Submit two messages in the same round, verify the reply order of two sessions with a fixed model, byte-by-byte export of four attachments and generated files, and quit. | [Implementation · tests/host/agents/worker-toolbox.mjs][src11] |
| `node tests/run-scenarios.mjs d53-gateway-delivery-peer` | Concurrent delivery of four files task, checking file lists one by one in independent WebSocket sessions, comparing the final draft order of the two sessions, and exporting all files. | [Implementation · tests/host/agents/worker-toolbox.mjs][src11] |
| `node tests/run-scenarios.mjs d53-gateway-files` | Execute the tool to merge and check the response and output, read the output to verify the blocking time and progress of other sessions. | [Implementation · tests/host/agents/worker-toolbox.mjs][src11] |
| `node tests/run-scenarios.mjs d53-gateway-idle` | When the gateway is idle, collect the number of serial port reads and unrelated wakeups, and end the session. | [Implementation · tests/host/agents/worker-toolbox.mjs][src11] |
| `node tests/run-scenarios.mjs d53-linux-dontneed` | After releasing anonymous pages, read back zeros page by page. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-linux-faults-1` | One thread writes to their respective anonymous pages first, verifies the content, and records the total number of operations and elapsed time. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-linux-faults-2` | Two threads initially write to their respective anonymous pages, verify the content, and record the total number of operations and elapsed time. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-linux-faults-4` | 4 threads first write to their respective anonymous pages, verify the content, and record the total number of operations and elapsed time. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-linux-faults-8` | 8 threads initially write to their respective anonymous pages, verify the content, and record the total number of operations and elapsed time. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-linux-file-read` | Read 1 MiB from a regular file, verify the length and content. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-linux-file-write` | Write 1 MiB at a time, reopen and verify the length and content. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-linux-fork-cow` | Multi-threaded parent process forks, both sides modify private pages and check contents respectively, collecting duplicate write page faults and PCID refresh counts. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-linux-map-1g` | Map 1 GiB anonymous private memory, write page by page and read back all. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-linux-map-64m` | Map 64 MiB anonymous private memory, write sequentially page by page and read back all. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-linux-map-changes` | Multi-threaded process executes mmap, munmap, mprotect, respectively records the number of pauses and duration. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-linux-mixed` | Concurrently execute file read/write, futex wait, and mapping changes, verify the results. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-linux-pipe-writev` | Concurrent writev writes to the same pipe, verifying message integrity one by one. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-linux-stack-4m` | Recursive stack overflow of 4 MiB, check return value and exit status. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-linux-syscalls-1` | One thread repeatedly calls getppid, checks the return value, and records the total number of operations and elapsed time. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-linux-syscalls-2` | Two threads repeatedly call getppid, verify the return value, and record the total number of operations and elapsed time. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-linux-syscalls-4` | 4 threads repeatedly call getppid, verify the return value, and record the total number of operations and elapsed time. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-linux-syscalls-8` | 8 threads repeatedly call getppid, verify the return value, and record the total number of operations and elapsed time. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-linux-thread-exit` | Waiting for each sub-thread to exit, recording the number of result objects created when the thread exits. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-linux-tlb-visible` | Two core threads read and write the same valid new mapping after synchronization, verifying the new content. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-linux-unmap-1g` | Release 1 GiB mapping, record time, INVPCID instruction count, and total invalidation count. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-linux-yield` | Record the return value of sched_yield and errno, and compare with the host. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-lock-release` | Submit 32 same-core carriers during lock holding, check and record the entry count sequentially, and record the duration from unlocking to entry and the target core steal. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-manifest-1000` | Publish 1000 versions continuously in memory, read the latest version, verify the revision number and the last written value of eight pages, and report the reading time. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-manifest-10000` | Publish 10000 versions continuously in memory, read the latest version, verify the revision number and the last written value of eight pages, and report the reading time. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-model-delta` | Take SHA-256 of three text increments and end usage for the same provider in blocks, verify boundaries, order, and content. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-net-block` | Lossless TCP echo byte-by-byte verification of 1 MiB, while completing 128 pairs of read/write and 16 readiness notifications. Record retransmission counts, 0 as valid reading. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-net-block-loss` | Same load uses single-phase configuration `netstack.drop_every=50` injection for packet loss. Check full echo, actual packet loss, and retransmission. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-observe-events` | Observe an activity, another activity performs 20 transitions and delivers 10 irrelevant events; verify the order of real subscription wakeups, fake subscription interruptions, and status notifications. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-publish-1024` | Modify one of the 1024 logical pages, verify the new and old content, and collect the publishing duration, traversed page count, and copied bytes. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-publish-16384` | Modify one logical page out of 16384, verify the new and old content, and collect the publishing duration, traversed page count, and copied bytes. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-publish-262144` | Modify one logical page out of 262144, verify the new and old content, and collect the publishing duration, traversed page count, and copied bytes. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-stream-builtin` | Register `register_call` to receive and hold `Call` processor, verify 16 times the call parameters and return values. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-stream-builtin-word` | Register a synchronization handler with `register_word_call`, verify the same input, and write the result back through the borrowed register slot. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-stream-clean-edge` | The same input area is first made cross-page read-only, then passed through pre-connection or delayed connection boundary; both paths are compared with the entire expected byte. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-stream-const-read` | Read non-aligned words with fixed offset across pages and verify output byte by byte. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-stream-const-write` | Write non-aligned words with fixed offset across pages and verify each byte in the entire area. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-stream-indexed` | Write and read across pages using register offset, verify region, copy result and adjacent bytes. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-stream-region-call` | Sub-interface writes data across pages, caller reads back after return and compares with complete reference area. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-stream-region-edge` | Compare the results of two complete regions by pre-connecting and post-connecting fragment boundaries on the same input. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-timeline-10` | Build a front end projection with 10 real historical entries, compare each entry with the in-memory version one by one, and record copied bytes. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-timeline-100` | Build a front end projection with 100 real historical entries, compare each entry with the in-memory version one by one, and record copied bytes. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-timeline-1000` | Build a front end projection with 1000 real history entries, compare each entry with the in-memory version one by one, and record copied bytes. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-trace-memory` | Verify the per-timepoint memory samples and runtime status for the full, 8-core, 1024 MiB replay. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-transfer-bytes` | Guest confirmed the program stream timing is closed, disassembled the transfer functions of this ELF, recorded the actual byte fingerprint and rdtsc instruction count. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-wake-10` | Send 10 numbered messages to the same owner, verify receipt of all once, and record the send and receive times for each message individually. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-wake-100` | Send 100 numbered messages to the same owner, verify all received once, and record the send and receive times for each message individually. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-wal-trace` | From the complete gateway original trace, verify the group end, event content, and notification order, and list overlapping with core, group internal migration core, and missing readings. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-websocket-waiters` | Read the original snapshot of the entire gateway, and in the 10000th round, verify the number of waiters and the connection list one by one. | [Implementation · tests/d53][src12] |
| `node tests/run-scenarios.mjs delegation-reply-versions` | Two open exits successively awaken the same delegate, the same response appears only once, the text is modified to reuse the response target and add a version, clicking generates an independent response. | [Implementation · tests/scenarios/delegation-reply-versions.mjs][src13] |
| `node tests/run-scenarios.mjs design-binding-repair` | In host driver real program stream, check patch exit, cross-environment patch interface, nested patch area activity and frame, and trial run write isolation. | [Implementation · tests/scenarios/design-binding-repair.mjs][src14] |
| `node tests/run-scenarios.mjs design-identity-activity` | Use production service to verify identity, cascade delete, index wake up, receipt order, wait, cancel, context derivation, and new area after failure. Device use case checks the objects received by the driver, caller, and parameters, and verifies both success and failure return results. | [Implementation · tests/scenarios/design-identity-activity.mjs][src15] |
| `node tests/run-scenarios.mjs design-stream-edits` | Queue five edits on the real edge table, verify the state before and after the boundary and when rejecting. Check the rollback checkpoint and rebind code after translation in the host. | [Implementation · tests/scenarios/design-stream-edits.mjs][src16] |
| `node tests/run-scenarios.mjs dispatch-1cpu` | QEMU 1 core. Verify actual dispatch core, waiting and recovery order. | [Implementation · components/activity][src0] |
| `node tests/run-scenarios.mjs dispatch-2cpu` | QEMU 2 cores. Verify actual dispatch cores, waiting and recovery order. | [Implementation · components/activity][src0] |
| `node tests/run-scenarios.mjs dispatch-4cpu` | QEMU 4 cores. Verify actual dispatch cores, waiting and recovery order. | [Implementation · components/activity][src0] |
| `node tests/run-scenarios.mjs dispatch-8cpu` | QEMU 8 cores. Verify actual dispatch cores, waiting and recovery order. | [Implementation · components/activity][src0] |
| `node tests/run-scenarios.mjs dispatch-smp` | At least two CPUs are dispatched to handle activities. Waiters only resume execution after their dependencies complete and the wait is removed. | [Implementation · tests/scenarios/dispatch-smp.mjs][src17] |
| `node tests/run-scenarios.mjs domain-basic` | Check ring 3 round trip, page continuation, floating point status, page permissions, same address isolation, preemption, and three positive time costs. | [Implementation · tests/scenarios/domain-basic.mjs][src18] |
| `node tests/run-scenarios.mjs domain-shared-exec` | 32 address spaces share execution pages, checking physical frame occupancy difference, write faults, and last reference release. | [Implementation · tests/scenarios/domain-shared-exec.mjs][src19] |
| `node tests/run-scenarios.mjs domain-smp` | All three remote cores observe the mapping revocation. Execution resumes on another core and reads the new value. A separate address space retains the original value. | [Implementation · tests/scenarios/domain-smp.mjs][src20] |
| `node tests/run-scenarios.mjs domain-threads` | Four cores are involved, mapping confirmation and page fault mask are all 0xf, four stacks and TLS are correctly remapped. | [Implementation · tests/scenarios/domain-threads.mjs][src21] |
| `node tests/run-scenarios.mjs echo` | Message wakes up A, B receives A's reply, and the serial port sequentially displays echo and `smoke: ok`. | [Implementation · tests/scenarios/echo.mjs][src22] |
| `node tests/run-scenarios.mjs environment-delete-boundary` | After submission, check the open slot number. Remove the binding area at runtime, pause within the same activity after crossing the boundary, and rebind the original slot, counting from 7 to 42. | [Implementation · tests/scenarios/environment-delete-boundary.mjs][src23] |
| `node tests/run-scenarios.mjs fragment` | The handwritten native fragment returns the expected exit. After recording the division-by-zero offset, rerun the valid fragment in the same boot. | [Implementation · tests/scenarios/fragment.mjs][src24] |
| `node tests/run-scenarios.mjs gateway-replay` | Write 1,000 lines of original text, handover and output in the same session. Decode and fix output version independently per version, compare with browser snapshot item by item, report the writing time per line. Smoke test can set AGENT_OS_INCREMENTAL_ROWS=9. | [Implementation · tests/scenarios/gateway-replay.mjs][src25] |
| `node tests/run-scenarios.mjs harness-model` | Two wakeups generate five request rounds. The tool result brings back the correct ID, the model reads one call error and corrects it, finally returning the complete response. | [Implementation · tests/scenarios/harness-model.mjs][src26] |
| `node tests/run-scenarios.mjs heap-balance` | 8 carriers synchronize allocation and release of ten block sizes, checking 80 blocks in use with each content intact, after release active heap bytes, frame bytes and total occupied bytes return to before allocation. | [Implementation · tests/scenarios/heap-balance.mjs][src27] |
| `node tests/run-scenarios.mjs http-server-capacity` | 16 WebSocket echo connections, exceeding upgrade returns 503, normal GET returns 200. After the gateway closes idle persistent connections, the only HTTP quota can be reused again. | [Implementation · tests/scenarios/http-server-capacity.mjs][src28] |
| `node tests/run-scenarios.mjs linux-busy-dispatch` | The target core continuously performs user-space computation, while another core wakes up the thread on the same target core 16 times, reporting successful futex wakeups to the p50 and p99 of the start to run time. | [Implementation · components/linux][src29] |
| `node tests/run-scenarios.mjs linux-busybox` | Static BusyBox's sh runs cat, wc, awk in file view to check each item, four-line and grouped averages. | [Implementation · tests/scenarios/linux-busybox.mjs][src30] |
| `node tests/run-scenarios.mjs linux-closed-paths` | Verify that closed operations return ENOENT for undeclared paths, while preserving declared slots and locally created behavior. | [Implementation · tests/scenarios/linux-closed-paths.mjs][src31] |
| `node tests/run-scenarios.mjs linux-exit-group` | The non-main thread terminates the entire process, compare output and exit status. | [Implementation · tests/scenarios/linux-exit-group.mjs][src32] |
| `node tests/run-scenarios.mjs linux-file-locks` | Check for interval conflicts between POSIX and OFD record locks, close and release, wait and wake up, interruption and deadlock, and verify flock independent arbitration. | [Implementation · tests/scenarios/linux-file-locks.mjs][src33] |
| `node tests/run-scenarios.mjs linux-file-sharing` | The child process sees writes from the parent process that have not yet been synchronized, after the child process writes back, the parent process can read the new value from the mapping and file descriptor. | [Implementation · tests/scenarios/linux-file-sharing.mjs][src34] |
| `node tests/run-scenarios.mjs linux-file-windows` | A bounded window, after being shared and expanded, allows adjacent windows on the same page to still publish independently, with private mappings retaining their own values. | [Implementation · tests/scenarios/linux-file-windows.mjs][src35] |
| `node tests/run-scenarios.mjs linux-gnu-grep` | Dynamic GNU grep processes the same input, bytes, and exit status as the host. | [Implementation · tests/scenarios/linux-gnu-grep.mjs][src36] |
| `node tests/run-scenarios.mjs linux-gnu-sed` | Dynamic GNU sed processes the same input, bytes, and exit status as the host. | [Implementation · tests/scenarios/linux-gnu-sed.mjs][src37] |
| `node tests/run-scenarios.mjs linux-gnu-sort` | Dynamic GNU sort produces the same output, byte for byte, and exit status as the host. | [Implementation · tests/scenarios/linux-gnu-sort.mjs][src38] |
| `node tests/run-scenarios.mjs linux-hello` | The static ELF from this assembly writes a line of standard output and exits in ring 3, the program object hash matches the host. | [Implementation · tests/scenarios/linux-hello.mjs][src39] |
| `node tests/run-scenarios.mjs linux-libc` | Static C program reads CSV, same activity is retried with original open after re-binding, reads back A=3, B=6 from result object. | [Implementation · tests/scenarios/linux-libc.mjs][src40] |
| `node tests/run-scenarios.mjs linux-mapped` | The core checks each synchronization point's version and content in the shared mapping, as well as borrowing, releasing, and preemption. | [Implementation · tests/scenarios/linux-mapped.mjs][src41] |
| `node tests/run-scenarios.mjs linux-memory-admission` | Running 32 Linux processes under 4 GiB, 8 vCPU, pushing physical memory to kernel reserved watermark. Checking mmap returns ENOMEM, kernel emergency allocation, 31 peers' output and stdout retry. | [Implementation · tests/scenarios/linux-memory-admission.mjs][src42] |
| `node tests/run-scenarios.mjs linux-named-interface` | QEMU runs an embedded CSV program. It uses the system call `0x41534f53` to request an unbound `clock`, binds it afterwards to obtain a U64, exits normally in Ring 3 and writes two sets of averages. | [Implementation · tests/scenarios/linux-named-interface.mjs][src43] |
| `node tests/run-scenarios.mjs linux-null-bindings` | Verification, trial run, and restore will inherit empty device entries, with existing user bindings taking priority. | [Implementation · tests/scenarios/linux-null-bindings.mjs][src44] |
| `node tests/run-scenarios.mjs linux-null-device` | Native Linux and guest check the character device number of /dev/null, EOF, write and positioning return values. | [Implementation · tests/scenarios/linux-null-device.mjs][src45] |
| `node tests/run-scenarios.mjs linux-pipe` | Process signals, SIGPIPE, poll readiness, hangup output, and exit status are consistent with the host. | [Implementation · tests/scenarios/linux-pipe.mjs][src46] |
| `node tests/run-scenarios.mjs linux-pthreads` | The results of futex and join are consistent with the host, at least two threads are running in parallel in the same address space. | [Implementation · tests/scenarios/linux-pthreads.mjs][src47] |
| `node tests/run-scenarios.mjs linux-pty` | Native Linux and guest run the same program, verify pseudo-terminal line discipline, foreground process group, control terminal unbinding and hangup signal. | [Implementation · tests/scenarios/linux-pty.mjs][src48] |
| `node tests/run-scenarios.mjs linux-pty-namespace` | Verify that the derived, trial run, and twice restored environments can independently open terminal number 0 and retain the user's existing device bindings. | [Implementation · tests/scenarios/linux-pty-namespace.mjs][src49] |
| `node tests/run-scenarios.mjs linux-shell` | BusyBox sh provides full output consistent with the host for pipes, redirection, substitution, background jobs, and wait. | [Implementation · tests/scenarios/linux-shell.mjs][src50] |
| `node tests/run-scenarios.mjs linux-socket-rights` | Pass open files and pseudo-terminals via Unix stream sockets, verify shared offset, truncation, CLOEXEC and recycling after closing. | [Implementation · tests/scenarios/linux-socket-rights.mjs][src51] |
| `node tests/run-scenarios.mjs linux-syscalls` | Two core threads execute getpid, clock_gettime, and futex simultaneously, checking process ID, monotonic clock, and value mismatch returns EAGAIN, reporting the time taken sequentially. | [Implementation · components/linux][src29] |
| `node tests/run-scenarios.mjs linux-vfs-sync` | Core verifies buffer write submission, failure, cancellation rollback, and stdout periodic publishing. | [Implementation · tests/scenarios/linux-vfs-sync.mjs][src52] |
| `node tests/run-scenarios.mjs linux-vm-exec` | Child process writes to private page, then exec same ELF, old mapping should have been removed, parent process four pages original data intact; report number of resident pages before exec and number of old mapping pages after exec. | [Implementation · components/linux][src29] |
| `node tests/run-scenarios.mjs linux-vm-private` | After fork, child writes, parent reads and writes, child reads again, checking bidirectional isolation of the same private page. | [Implementation · components/linux][src29] |
| `node tests/run-scenarios.mjs linux-vm-protect` | The child process writes to its own read-only mapping and receives a SIGSEGV; the parent process changes the read-only mapping back to writable and reads the new value. | [Implementation · components/linux][src29] |
| `node tests/run-scenarios.mjs linux-vm-shared` | After fork, according to the pipe handover order, both parent and child can see each other's writes to MAP_SHARED pages. | [Implementation · components/linux][src29] |
| `node tests/run-scenarios.mjs linux-vm-smp-protect` | In the same dual-core handoff, after mprotect returns read-only, remote writes must receive SIGSEGV. | [Implementation · components/linux][src29] |
| `node tests/run-scenarios.mjs linux-vm-smp-region` | Provide a page area through file binding, where the writer modifies each byte of MAP_SHARED, and another core reads back byte by byte, reporting the actual core numbers. | [Implementation · components/linux][src29] |
| `node tests/run-scenarios.mjs linux-vm-smp-remap` | Sequentially unmap and remap pages 1, 8, 64, perform byte-by-byte comparison of the new content between two cores, report the nanoseconds and page count for each munmap. | [Implementation · components/linux][src29] |
| `node tests/run-scenarios.mjs linux-vm-smp-unmap` | Two different client CPUs have threads that first read the same test page, then after unmapping and returning, are read by remote threads; the parent process must receive both the remote ready byte and the SIGSEGV termination status simultaneously. | [Implementation · components/linux][src29] |
| `node tests/run-scenarios.mjs linux-vm-sparse` | In 256 pages, only 3 pages are written, reading back three data locations. Use mincore to report the number of resident pages and the ratio with the touched page count, record the reason if this statistic is not available. | [Implementation · components/linux][src29] |
| `node tests/run-scenarios.mjs linux-vm-unmap` | The child process reads after unmapping itself, and the parent process verifies SIGSEGV from the wait state. | [Implementation · components/linux][src29] |
| `node tests/run-scenarios.mjs linux-vm-zero` | Check each byte of anonymous mappings, new brk pages, ELF bss, and zeroed stack pages on first use. | [Implementation · components/linux][src29] |
| `node tests/run-scenarios.mjs --timeout 180 m4-browser` | Headless Firefox sends message, reads two columns, clicks and takes screenshot in display, reconnects to read the same original message's click reply. | [Implementation · tests/scenarios/m4-browser.mjs][src53] |
| `node tests/run-scenarios.mjs --timeout 180 m4-browser-quiet` | Default configuration Firefox check bar chart and click response, entire runtime UART at most two lines, per request, handover and tool output are all judged as failure. Default closed record before merge can reproduce Q056 baseline failure. | [Implementation · tests/scenarios/m4-browser-quiet.mjs][src54] |
| `node tests/run-scenarios.mjs --timeout 180 m4-demo` | Two consecutive transfers from the original request to the worker, program stream, read category average, publish display and click A, the original message receives the corresponding response. | [Implementation · tests/scenarios/m4-demo.mjs][src55] |
| `node tests/run-scenarios.mjs measure-echo` | Reconstruct the two wake-up measurement records of the second occurrence based on event ID, cause, Agent, and activity. The second message was sent during runtime with no sample loss on each CPU. | [Implementation · tests/scenarios/measure-echo.mjs][src56] |
| `node tests/run-scenarios.mjs memory-bytes` | The core buffer and Linux ELF are byte-by-byte verified for filling, copying, and sentinels at the beginning and end, covering 0, 1, 63, 64, 4095, 4096, 65537, 2 MiB, and four sets of page offsets. Linux also passes the same data through a pipe and compares the output with the host running the same ELF. | [Implementation · tests/scenarios/memory-bytes.mjs][src57] |
| `node tests/run-scenarios.mjs model-burst-1024` | QEMU. 1,024 callers submitting in batch, verifying all admission, completion, per-caller response and usage. The number of new client connections and the simultaneous connections observed by the provider are each at most 16. | [Implementation · tests/scenarios/model-burst-1024.mjs][src58] |
| `node tests/run-scenarios.mjs model-history` | Four real model submissions in the same session. Fixed provider computes SHA-256 of the original HTTP request body, and verifies the digest from the complete history independently encoded in each round. | [Implementation · tests/scenarios/model-history.mjs][src59] |
| `node tests/run-scenarios.mjs model-https` | TLS proxy forwards four requests. First verify the successful comparison of the independent agent, then verify the other agent after 429, disconnection, and recovery, only recording the final usage. | [Implementation · tests/scenarios/model-https.mjs][src60] |
| `node tests/run-scenarios.mjs model-idle-pool` | Host. Two providers respectively are constrained by their own idle connection upper limit and expiration time, checking reuse, actual release, and the other provider's connection. | [Implementation · tests/scenarios/model-idle-pool.mjs][src61] |
| `node tests/run-scenarios.mjs model-io` | Upon receiving rate limiting and circuit breaking, retry with the original prompt and cached key. The final context only contains the complete response, and it counts as one usage for this Agent. | [Implementation · tests/scenarios/model-io.mjs][src62] |
| `node tests/run-scenarios.mjs model-large` | Fixed provider fills 512 KiB request body from TCP, compares length and SHA-256 with all generated bytes. Client submits to response time only reports. | [Implementation · tests/scenarios/model-large.mjs][src63] |
| `node tests/run-scenarios.mjs model-provider-pause` | QEMU. The local HTTPS provider returns a 429 with Retry-After of 1 for the first request. In-flight limit is 1, the provider has no new requests within the whole second, and then completes the four requests in the order of 0, 0, 1, 2, 3. | [Implementation · tests/scenarios/model-provider-pause.mjs][src64] |
| `node tests/run-scenarios.mjs model-rate-windows` | Host. Use the production scheduler and controllable clock to check for queue pause and resume FIFO, and limit flow by request count and actual reported token count separately. | [Implementation · tests/scenarios/model-rate-windows.mjs][src65] |
| `node tests/run-scenarios.mjs --timeout 120 --config "$provider_conf" model-real` | Real HTTPS provider gives non-empty response, after completion the Agent has positive output usage. Configuration variables and browser steps see [M3 Manual](M3.md). | [Implementation · tests/scenarios/model-real.mjs][src66] |
| `node tests/run-scenarios.mjs model-streams` | The provider waits for 128 different requests to arrive before responding, each stream must fully return its own answer. Report the cumulative submission and result retrieval time for each stream on the client, total duration, and p50/p99, with shared progress time listed separately. | [Implementation · tests/scenarios/model-streams.mjs][src67] |
| `node tests/run-scenarios.mjs net-http-ws` | GET returns the agreed media type and body, WebSocket echoes UTF-8 messages with a random tag as-is. | [Implementation · tests/scenarios/net-http-ws.mjs][src68] |
| `node tests/run-scenarios.mjs net-model-http` | The simulator sends two random text fragments, and the client receives each increment, stop reason, single dose, and SSE terminator in sequence. | [Implementation · tests/scenarios/net-model-http.mjs][src69] |
| `node tests/run-scenarios.mjs q2-delivery-1cpu` | QEMU 1 core. Validate each recipient's wake sequence and count per release group. | [Implementation · components/activity][src0] |
| `node tests/run-scenarios.mjs q2-delivery-2cpu` | QEMU 2 cores. Validate each recipient's wake sequence and count per release group. | [Implementation · components/activity][src0] |
| `node tests/run-scenarios.mjs q2-delivery-4cpu` | QEMU 4 cores. Verify each recipient's wake sequence and count per release group. | [Implementation · components/activity][src0] |
| `node tests/run-scenarios.mjs q2-delivery-8cpu` | QEMU 8 cores. Validate each recipient's wake sequence and count per release group. | [Implementation · components/activity][src0] |
| `node tests/run-scenarios.mjs q2-trace-wakes` | QEMU 8 cores. Read Q1_WAKE_TRACE, compare in rounds the recipient Agent, trigger ID and uniqueness for two groups of whole playback, and count unplanned wakeups. | [Implementation · tests/scenarios/q2-trace-wakes.mjs][src70] |
| `node tests/run-scenarios.mjs quiet-uart` | Measurement closed, same core, empty volume respectively complete 1 question and 16 questions of steward, routing, worker and shell full path from gateway. Count by original UART bytes, start and shutdown line numbers must be equal respectively, during runtime each question only accepts one optional collection begin ID and end ID, list prefix and count of out-of-limit or path records. | [Implementation · tests/scenarios/quiet-uart.mjs][src71] |
| `node tests/run-scenarios.mjs ready-fifo` | Wake up 8 waiting activities sequentially on a single core, and verify the actual Harness start order against the sequential readiness order. | [Implementation · tests/scenarios/ready-fifo.mjs][src72] |
| `node tests/run-scenarios.mjs review-03` | Review 3: Public program entry creates separately the builtin and stream activities, and gives the results by the correct executor. | [Implementation · tests/review.mjs][src73] |
| `node tests/run-scenarios.mjs review-04` | Review 4: Semantic events published from environment and program stream can be adjudicated or delivered with tags. | [Implementation · tests/review.mjs][src73] |
| `node tests/run-scenarios.mjs review-05` | Review 5: Three subscription create and delete paths each emit an object change, index updates with submission. | [Implementation · tests/review.mjs][src73] |
| `node tests/run-scenarios.mjs review-06` | Reviewer 6: The waiter can be replaced, another Agent completes during the conflict, and the restorer retrieves the original content. | [Implementation · tests/review.mjs][src73] |
| `node tests/run-scenarios.mjs review-07` | Review 7: When one activity is replying to the original message and the same context receives another message, two activities reply to the original text separately. | [Implementation · tests/scenarios/review-07.mjs][src74] |
| `node tests/run-scenarios.mjs review-08` | Review 8: Four-core four-times through examples all continue from the original instruction and original parameters, measuring the ability to pair cross-core binding and retry. | [Implementation · tests/scenarios/review-08.mjs][src75] |
| `node tests/run-scenarios.mjs review-09` | After four implementers are deleted, the current and pending bindings are all reopened again, and after recovery, the original slot is missing when accessing the report. | [Implementation · tests/review.mjs][src73] |
| `node tests/run-scenarios.mjs review-10` | Review 10: Display, model, and stream bind the three implementations via the same named interface, obtaining the same results for the same parameters. | [Implementation · tests/review.mjs][src73] |
| `node tests/run-scenarios.mjs review-11` | Review 11: Complete alternative fragment repair, multi-value reply and area sampling from registered tool definitions. | [Implementation · tests/review.mjs][src73] |
| `node tests/run-scenarios.mjs review-12` | Review 12: Checkpoints only restore to original position, queued edges and bindings are only submitted once at real exit. | [Implementation · tests/review.mjs][src73] |
| `node tests/run-scenarios.mjs review-13` | Review 13: Skip writing that does not produce a version or change notification; submit the real write once through the alias. | [Implementation · tests/review.mjs][src73] |
| `node tests/run-scenarios.mjs review-14` | Review 14: Check all system Agent implementations' normal dependencies from Cargo metadata. | [Implementation · workers][src76] |
| `node tests/run-scenarios.mjs review-15` | Review 15: Waiting graph points to actual model request, activity is not resent during slow response period. | [Implementation · tests/review.mjs][src73] |
| `node tests/run-scenarios.mjs review-16` | Review 16: The flow is disconnected, retry, and the partial output is rolled back, while the submission of another writer and the final complete response are retained. | [Implementation · tests/review.mjs][src73] |
| `node tests/run-scenarios.mjs review-17` | Review 17: Two consecutive appends, each time both subscribers receive the same increment event from the correct source. | [Implementation · tests/review.mjs][src73] |
| `node tests/run-scenarios.mjs review-19` | Review 19: The model receives valid tools and environment parameter descriptions after the slot is deleted. | [Implementation · runtime/harness][src77] |
| `node tests/run-scenarios.mjs sched-policy` | The same four-core load is scheduled using FIFO and strategy scheduling, with the dependency chain completion order being valid and the chain tail completing earlier under the strategy. | [Implementation · tests/scenarios/sched-policy.mjs][src78] |
| `node tests/run-scenarios.mjs semantic-subscribe` | Three batches of events cover rejection, model failure, and timeout. Check the wake-up counts for both regular and semantic subscriptions and the undetermined flags. | [Implementation · tests/scenarios/semantic-subscribe.mjs][src79] |
| `node tests/run-scenarios.mjs session-versions-32` | Single startup concurrently advances 32 sessions in three steps on 8 cores. Check initial values, revision numbers, 17 bytes, and frame sums per session. | [Implementation · tests/scenarios/session-versions-32.mjs][src80] |
| `node tests/run-scenarios.mjs session-versions-64` | The same verification is expanded to 64 sessions, checking each step's independent identity, version, bytes, and frames. | [Implementation · tests/scenarios/session-versions-64.mjs][src81] |
| `node tests/run-scenarios.mjs smp` | The carrier is executed separately on CPU 0, 1, 2, 3 during the same startup. | [Implementation · tests/scenarios/smp.mjs][src82] |
| `node tests/run-scenarios.mjs store-commit-timers` | Three core updates memory object, the 4th core checks eight different tool timers each wake up once, and the wake up clock is not earlier than their respective deadlines, report late p50, p99. | [Implementation · tests/scenarios/store-commit-timers.mjs][src83] |
| `node tests/run-scenarios.mjs stream-checkpoint` | Single core long loop encounters timer at checkpoint yields, another activity completes, loop continues from original frame and original instruction. | [Implementation · tests/scenarios/stream-checkpoint.mjs][src84] |
| `node tests/run-scenarios.mjs stream-edit-order` | 8 concurrent writers edit 8 exits of a shared stream and their respective private streams. Check all targets step by step in append, replace, and redirect modes, verifying the identity of the shared stream and the eight private streams. | [Implementation · tests/scenarios/stream-edit-order.mjs][src85] |
| `node tests/run-scenarios.mjs stream-example` | Link fragment, environment, iteration boundary change version and report. Check group count, mean and two waiting corresponding measurements. | [Implementation · tests/scenarios/stream-example.mjs][src86] |
| `node tests/run-scenarios.mjs stream-runtime` | Same activity sequentially records code missing, division by zero and end, restores the retained numerator, result equals 4. | [Implementation · tests/scenarios/stream-runtime.mjs][src87] |
| `node tests/run-scenarios.mjs stream-tools` | Only through naming the kernel call to complete the edge, bind double, and redo the original instruction. Prefix execute once, read back 42, each call has correct measurement attribution. | [Implementation · tests/scenarios/stream-tools.mjs][src88] |
| `node tests/run-scenarios.mjs stream-trial` | Copies start from the same frame and area, trial run writes are isolated. After submitting modifications, the main stream uses the new version on the next boundary. | [Implementation · tests/scenarios/stream-trial.mjs][src89] |
| `node tests/run-scenarios.mjs tcp-client` | Client connects to host service, receives HTTP 200, host receives a streaming request with content 'tcp' in a stream. | [Implementation · tests/scenarios/tcp-client.mjs][src90] |
| `node tests/run-scenarios.mjs tcp-echo-1024` | QEMU. The client establishes all 1,024 TCP connections, each sending its own byte sequence to the host loopback service. After preheating, each connection reads back at least 1 KiB, verifying each byte against the sent value. | [Implementation · tests/scenarios/tcp-echo-1024.mjs][src91] |
| `node tests/run-scenarios.mjs tcp-server` | Host sends `host ping` to client, reads back the complete `guest pong`, and sends an acknowledgment byte. | [Implementation · tests/scenarios/tcp-server.mjs][src92] |
| `node tests/run-scenarios.mjs tls-client` | Received certificate completes HTTPS and reads back the body, error hostname and expired certificate are respectively rejected by the client. | [Implementation · tests/scenarios/tls-client.mjs][src93] |
| `node tests/run-scenarios.mjs tls-echo-1024` | QEMU. All 1,024 connections completed trusted TLS handshake. After preheating, each connection reads back at least 1 KiB, byte-by-byte verification, finally verifying the minimum, maximum, and total bytes from the serial port. | [Implementation · tests/scenarios/tls-echo-1024.mjs][src94] |
| `node tests/run-scenarios.mjs tls-proxy` | Client trusts temporary CA, receives two simulated replies through TLS proxy, 6 token usage and end marker. | [Implementation · tests/scenarios/tls-proxy.mjs][src95] |
| `node tests/run-scenarios.mjs tool-bind-open` | Missing files do not appear in the directory before re-binding. After re-binding, the original activity continues and reads the specified bytes, while verifying and rejecting again before opening the explicitly declared open slot. | [Implementation · tests/scenarios/tool-bind-open.mjs][src96] |
| `node tests/run-scenarios.mjs tool-cancel` | Launch long background job. shell_cancel and subsequent shell_output(wait=true) both return original activity ID with cancelled. | [Implementation · tests/host/agents/worker-toolbox.mjs][src11] |
| `node tests/run-scenarios.mjs tool-carrier-capacity` | When external work fills the ordinary carrier, the tool keeps the retry count within 12 ms before release, and executes the closure once after release. | [Implementation · tests/scenarios/tool-carrier-capacity.mjs][src97] |
| `node tests/run-scenarios.mjs tool-deadline` | Front end waits 1 ms and then returns running and activity ID, followed by shell_output(wait=true) reading back the complete output and successful exit code from the original activity. | [Implementation · tests/host/agents/worker-toolbox.mjs][src11] |
| `node tests/run-scenarios.mjs tool-delegation-cleanup` | Two background jobs are running within the delegate. After the web page receives the delivery, querying these two IDs during the same startup must show canceled or reclaimed within the 180-second job lifespan. | [Implementation · tests/host/agents/worker-toolbox.mjs][src11] |
| `node tests/run-scenarios.mjs tool-file-pages` | After cross-round file overwrite, read the original version, verify the new version's logic length, missing path bindings, and permission revocations. Old page credentials fail to read after revocation. | [Implementation · tests/scenarios/tool-file-pages.mjs][src98] |
| `node tests/run-scenarios.mjs tool-job-lifetime` | The same delegate starts both front end and back end tasks sequentially. The front end is still running after waiting 1 ms. When the back end reaches the default 60-second timeout, both original activities have timed out, and the last front end read does not need to wait. | [Implementation · tests/host/agents/worker-toolbox.mjs][src11] |
| `node tests/run-scenarios.mjs tool-late-path` | shell prints prefix, then accesses dynamic missing path, binds input and continues. Verify original activity ID, prefix and suffix, and input bytes once each. | [Implementation · tests/host/agents/worker-toolbox.mjs][src11] |
| `node tests/run-scenarios.mjs tool-long-output` | Forward 32 KiB of actual command output from the gateway, retrieve it completely along the same activity by cursor and verify byte by byte. Report the number of shell calls, all tool calls, and model calls. | [Implementation · tests/scenarios/tool-long-output.mjs][src99] |
| `node tests/run-scenarios.mjs tool-private-file` | Two concurrent workers in a private environment each use file_write once to create a file with the same name, read back their UTF-8 bytes. | [Implementation · tests/host/agents/worker-toolbox.mjs][src11] |
| `node tests/run-scenarios.mjs tool-short` | Web Gateway → Fixed Provider → Worker. Front end short command returns complete stdout/stderr, exit code, and byte count in one response. | [Implementation · tests/host/agents/worker-toolbox.mjs][src11] |
| `node tests/run-scenarios.mjs tool-timers` | 4 agents each wait twice, with only one pickup per expiration, output 8 expiration to pickup durations and their distribution. | [Implementation · tests/scenarios/tool-timers.mjs][src100] |
| `node tests/run-scenarios.mjs transport-audit` | Check each host TCP server's small packet merging strategy, list the still enabled receivers and their source code locations. | [Implementation · tests/scenarios/transport-audit.mjs][src101] |
| `node tests/run-scenarios.mjs web-echo` | The host sends the original message with a tag via the web gateway, linking input, wake-up, and echo through the same conversation, original message, and activity. | [Implementation · tests/scenarios/web-echo.mjs][src102] |
| `node tests/run-scenarios.mjs --sparse web-gateway` | Firefox sends two messages consecutively on the release kernel page. The fixed model computes the sum of two numbers via `shell_run`, reads missing files. Check each Linux exit code, tool output, and visible replies under the corresponding original message. Host needs Firefox, geckodriver, and static `/bin/busybox`. | [Implementation · tests/scenarios/web-gateway.mjs][src103] |
| `node tests/run-scenarios.mjs --sparse --config /path/to/model-real.conf web-gateway-real` | Firefox initiates a small conversation by launching the kernel, verifying in the original message whether the configured model responds to the current generated tokens. | [Implementation · tests/scenarios/web-gateway-real.mjs][src104] |
| `node tests/run-scenarios.mjs web-model` | Send message from web page, simulate model first fills in code based on actual missing summary then fills in area. Original activity reads back 41, same original message displays intermediate version and final response. | [Implementation · tests/scenarios/web-model.mjs][src105] |

[src0]: ../components/activity
[src1]: ../tests/scenarios/activity-wait-target.mjs
[src2]: ../tests/scenarios/agent-wake-1000.mjs
[src3]: ../tests/scenarios/arp.mjs
[src4]: ../tests/scenarios/boot.mjs
[src5]: ../tests/scenarios/commit-notifications.mjs
[src6]: ../tests/scenarios/context-append.mjs
[src7]: ../tests/scenarios/context-organize.mjs
[src8]: ../tests/scenarios/context-paged.mjs
[src9]: ../tests/scenarios/context-shared-prefix.mjs
[src10]: ../tests/d52
[src11]: ../tests/host/agents/worker-toolbox.mjs
[src12]: ../tests/d53
[src13]: ../tests/scenarios/delegation-reply-versions.mjs
[src14]: ../tests/scenarios/design-binding-repair.mjs
[src15]: ../tests/scenarios/design-identity-activity.mjs
[src16]: ../tests/scenarios/design-stream-edits.mjs
[src17]: ../tests/scenarios/dispatch-smp.mjs
[src18]: ../tests/scenarios/domain-basic.mjs
[src19]: ../tests/scenarios/domain-shared-exec.mjs
[src20]: ../tests/scenarios/domain-smp.mjs
[src21]: ../tests/scenarios/domain-threads.mjs
[src22]: ../tests/scenarios/echo.mjs
[src23]: ../tests/scenarios/environment-delete-boundary.mjs
[src24]: ../tests/scenarios/fragment.mjs
[src25]: ../tests/scenarios/gateway-replay.mjs
[src26]: ../tests/scenarios/harness-model.mjs
[src27]: ../tests/scenarios/heap-balance.mjs
[src28]: ../tests/scenarios/http-server-capacity.mjs
[src29]: ../components/linux
[src30]: ../tests/scenarios/linux-busybox.mjs
[src31]: ../tests/scenarios/linux-closed-paths.mjs
[src32]: ../tests/scenarios/linux-exit-group.mjs
[src33]: ../tests/scenarios/linux-file-locks.mjs
[src34]: ../tests/scenarios/linux-file-sharing.mjs
[src35]: ../tests/scenarios/linux-file-windows.mjs
[src36]: ../tests/scenarios/linux-gnu-grep.mjs
[src37]: ../tests/scenarios/linux-gnu-sed.mjs
[src38]: ../tests/scenarios/linux-gnu-sort.mjs
[src39]: ../tests/scenarios/linux-hello.mjs
[src40]: ../tests/scenarios/linux-libc.mjs
[src41]: ../tests/scenarios/linux-mapped.mjs
[src42]: ../tests/scenarios/linux-memory-admission.mjs
[src43]: ../tests/scenarios/linux-named-interface.mjs
[src44]: ../tests/scenarios/linux-null-bindings.mjs
[src45]: ../tests/scenarios/linux-null-device.mjs
[src46]: ../tests/scenarios/linux-pipe.mjs
[src47]: ../tests/scenarios/linux-pthreads.mjs
[src48]: ../tests/scenarios/linux-pty.mjs
[src49]: ../tests/scenarios/linux-pty-namespace.mjs
[src50]: ../tests/scenarios/linux-shell.mjs
[src51]: ../tests/scenarios/linux-socket-rights.mjs
[src52]: ../tests/scenarios/linux-vfs-sync.mjs
[src53]: ../tests/scenarios/m4-browser.mjs
[src54]: ../tests/scenarios/m4-browser-quiet.mjs
[src55]: ../tests/scenarios/m4-demo.mjs
[src56]: ../tests/scenarios/measure-echo.mjs
[src57]: ../tests/scenarios/memory-bytes.mjs
[src58]: ../tests/scenarios/model-burst-1024.mjs
[src59]: ../tests/scenarios/model-history.mjs
[src60]: ../tests/scenarios/model-https.mjs
[src61]: ../tests/scenarios/model-idle-pool.mjs
[src62]: ../tests/scenarios/model-io.mjs
[src63]: ../tests/scenarios/model-large.mjs
[src64]: ../tests/scenarios/model-provider-pause.mjs
[src65]: ../tests/scenarios/model-rate-windows.mjs
[src66]: ../tests/scenarios/model-real.mjs
[src67]: ../tests/scenarios/model-streams.mjs
[src68]: ../tests/scenarios/net-http-ws.mjs
[src69]: ../tests/scenarios/net-model-http.mjs
[src70]: ../tests/scenarios/q2-trace-wakes.mjs
[src71]: ../tests/scenarios/quiet-uart.mjs
[src72]: ../tests/scenarios/ready-fifo.mjs
[src73]: ../tests/review.mjs
[src74]: ../tests/scenarios/review-07.mjs
[src75]: ../tests/scenarios/review-08.mjs
[src76]: ../agents
[src77]: ../runtime/harness
[src78]: ../tests/scenarios/sched-policy.mjs
[src79]: ../tests/scenarios/semantic-subscribe.mjs
[src80]: ../tests/scenarios/session-versions-32.mjs
[src81]: ../tests/scenarios/session-versions-64.mjs
[src82]: ../tests/scenarios/smp.mjs
[src83]: ../tests/scenarios/store-commit-timers.mjs
[src84]: ../tests/scenarios/stream-checkpoint.mjs
[src85]: ../tests/scenarios/stream-edit-order.mjs
[src86]: ../tests/scenarios/stream-example.mjs
[src87]: ../tests/scenarios/stream-runtime.mjs
[src88]: ../tests/scenarios/stream-tools.mjs
[src89]: ../tests/scenarios/stream-trial.mjs
[src90]: ../tests/scenarios/tcp-client.mjs
[src91]: ../tests/scenarios/tcp-echo-1024.mjs
[src92]: ../tests/scenarios/tcp-server.mjs
[src93]: ../tests/scenarios/tls-client.mjs
[src94]: ../tests/scenarios/tls-echo-1024.mjs
[src95]: ../tests/scenarios/tls-proxy.mjs
[src96]: ../tests/scenarios/tool-bind-open.mjs
[src97]: ../tests/scenarios/tool-carrier-capacity.mjs
[src98]: ../tests/scenarios/tool-file-pages.mjs
[src99]: ../tests/scenarios/tool-long-output.mjs
[src100]: ../tests/scenarios/tool-timers.mjs
[src101]: ../tests/scenarios/transport-audit.mjs
[src102]: ../tests/scenarios/web-echo.mjs
[src103]: ../tests/scenarios/web-gateway.mjs
[src104]: ../tests/scenarios/web-gateway-real.mjs
[src105]: ../tests/scenarios/web-model.mjs
