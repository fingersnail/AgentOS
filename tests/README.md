# Functional tests

Run `scripts/check.sh` for the host, kernel, QEMU and UEFI regression suite. Run `node tests/run-scenarios.mjs --list-all` to see the scenario selectors. Individual scenarios may require additional fixtures or external services.

| Command | Pass condition | Source |
| --- | --- | --- |
| `node tests/run-scenarios.mjs activity-1t` | 宿主 1 个线程。核对成环拒绝、定向中断、借用释放与活动结束、同优先级 FIFO。 | [实现 · components/activity][src0] |
| `node tests/run-scenarios.mjs activity-2t` | 宿主 2 个线程。核对成环拒绝、定向中断、借用释放与活动结束、同优先级 FIFO。 | [实现 · components/activity][src0] |
| `node tests/run-scenarios.mjs activity-4t` | 宿主 4 个线程。核对成环拒绝、定向中断、借用释放与活动结束、同优先级 FIFO。 | [实现 · components/activity][src0] |
| `node tests/run-scenarios.mjs activity-8t` | 宿主 8 个线程。核对成环拒绝、定向中断、借用释放与活动结束、同优先级 FIFO。 | [实现 · components/activity][src0] |
| `node tests/run-scenarios.mjs activity-wait-target` | 宿主。可写借用释放只唤醒相应对象的等待者，定向中断只移除指定活动的依赖，保存位置可继续并重新登记。 | [实现 · tests/scenarios/activity-wait-target.mjs][src1] |
| `node tests/run-scenarios.mjs agent-wake-1000` | 向 1000 个休眠 Agent 中的已订阅者投递合并事件。逐 ID 核对换出取回、精确唤醒、延迟及常驻内存。 | [实现 · tests/scenarios/agent-wake-1000.mjs][src2] |
| `node tests/run-scenarios.mjs arp` | virtio 网卡收到网关非零单播 MAC，硬件中断计数大于零。 | [实现 · tests/scenarios/arp.mjs][src3] |
| `node tests/run-scenarios.mjs boot` | 内核分配两页物理内存，跨页写入和读回两字节，串口给出 `boot: ok`。 | [实现 · tests/scenarios/boot.mjs][src4] |
| `node tests/run-scenarios.mjs commit-notifications` | 四个 Agent 互订对方的对象更新，各提交三次。接收时立即按通知版本读回作者和轮次，核对 12 个提交向 3 个同伴各交付一次，共 36 次。 | [实现 · tests/scenarios/commit-notifications.mjs][src5] |
| `node tests/run-scenarios.mjs context-append` | 开放段追加 1,000 个文本片段，与一次追加相同文本的封存内容逐字节核对，逐次报告追加耗时（ns）。旧内核的卷占用增量单列为 `context bytes`。冒烟可设 AGENT_OS_INCREMENTAL_ROWS=9。 | [实现 · tests/scenarios/context-append.mjs][src6] |
| `node tests/run-scenarios.mjs context-organize` | 模型摘要使段数和字节减少。稳定前缀保持相同，原用户消息仍能按哈希读出。 | [实现 · tests/scenarios/context-organize.mjs][src7] |
| `node tests/run-scenarios.mjs context-paged` | 宿主。66 个历史段与输出尾部共 67 段、665 字节。查询末尾无块读取，跨页视图按需读取描述页，撤回及派生保留正确偏移。 | [实现 · tests/scenarios/context-paged.mjs][src8] |
| `node tests/run-scenarios.mjs context-shared-prefix` | QEMU。四个上下文分别写 50 轮历史，逐轮核对共同前缀。核对串口报告的 32,000 字节封存前缀仅有一份。 | [实现 · tests/scenarios/context-shared-prefix.mjs][src9] |
| `node tests/run-scenarios.mjs d52-all` | 八页全部修改，核对内容与发布指标。 | [实现 · tests/d52][src10] |
| `node tests/run-scenarios.mjs d52-boundary` | 连续跨 16 个片段边界，收集每次跨界耗时以及实际回到运行时的次数。 | [实现 · tests/d52][src10] |
| `node tests/run-scenarios.mjs d52-dispatch` | 核对就绪领取顺序，八核竞争同一活动仅一个领取成功。Linux 线程在两组亲和掩码中切换并核对实际执行核。 | [实现 · tests/d52][src10] |
| `node tests/run-scenarios.mjs d52-fault-race` | 四个线程在四个核同时首次写同页和相邻页，核对每线程的数据，并要求已映射页缺页后继续执行的正数见证。 | [实现 · tests/d52][src10] |
| `node tests/run-scenarios.mjs d52-file-tools` | 十次调用涵盖写入、读取、重复或缺失匹配、成功替换和清空。逐次核对状态、内容、错误、退出码与截断位，记录每次文件调用的耗时、进程数、活动与对象分配数。 | [实现 · tests/d52][src10] |
| `node tests/run-scenarios.mjs d52-first-gib` | 同时保留 64 个 16 MiB 匿名映射，首次写满 1 GiB 并校验每页，报告耗时、缺页与新增映射的失效和 NMI。 | [实现 · tests/d52][src10] |
| `node tests/run-scenarios.mjs d52-gateway-idle` | 网关就绪后先解析转发端口，再静置 60 秒。首个请求读取首页，须返回 HTTP 200 且正文含 `<textarea`。记录请求时延、主循环、载体切换与八核停机占比，并用 `quit` 结束网关。 | [实现 · tests/d52][src10] |
| `node tests/run-scenarios.mjs d52-half` | 八页中隔页改四页，核对内容并采集同一组版本发布指标。 | [实现 · tests/d52][src10] |
| `node tests/run-scenarios.mjs d52-indexed` | 以寄存器作为偏移写三页，逐字节核对结果和三项计数。 | [实现 · tests/d52][src10] |
| `node tests/run-scenarios.mjs d52-interface` | 程序流调用另一程序流实现的接口 16 次，匹配调用及返回的时戳。 | [实现 · tests/d52][src10] |
| `node tests/run-scenarios.mjs d52-mapping-change` | 分别验证同进程另一核立即看到 munmap、mprotect 的结果。 | [实现 · tests/d52][src10] |
| `node tests/run-scenarios.mjs d52-one` | 八页对象中改一页，核对全部内容，记录该次发布的版本元数据字节和脏页数。 | [实现 · tests/d52][src10] |
| `node tests/run-scenarios.mjs d52-pcid` | 两个进程在同一核交替运行，对相同地址写入不同内容，始终读到各自的数据。 | [实现 · tests/d52][src10] |
| `node tests/run-scenarios.mjs d52-reader-writer` | 写者被计时器打断时，另一核的读者仍见已发布版本，跨边界后再次进入见新版本。 | [实现 · tests/d52][src10] |
| `node tests/run-scenarios.mjs d52-same-page` | 同片段四次写同页，核对全部字节，记录存储退出、拷贝字节与写页数。 | [实现 · tests/d52][src10] |
| `node tests/run-scenarios.mjs d52-shared-read` | 两个执行者同时持有同一区域的只读租约，均能取得同版本、同内容。 | [实现 · tests/d52][src10] |
| `node tests/run-scenarios.mjs d52-stack` | 同一槽位先后派发两个载体，首个改写 x87、SSE 与 MXCSR，第二个验证初始值。QMP 核对栈的两端可映射、相邻守护页未映射。 | [实现 · tests/d52][src10] |
| `node tests/run-scenarios.mjs d52-two-pages` | 交替写两页，核对最终覆盖次序和三项计数。 | [实现 · tests/d52][src10] |
| `node tests/run-scenarios.mjs d52-wake-chain` | 12 个已等待活动逐个唤醒下一个，首个信号后由载体自行进入。 | [实现 · tests/d52][src10] |
| `node tests/run-scenarios.mjs d52-wake-child` | 结束 12 个子活动，由活动组件自动派发各自正在等待的父活动。 | [实现 · tests/d52][src10] |
| `node tests/run-scenarios.mjs d52-wake-subscription` | 发布匹配各自订阅的事件，等待 12 个活动自动重新进入。 | [实现 · tests/d52][src10] |
| `node tests/run-scenarios.mjs d52-writer-fifo` | 写者竞争同一区域，后到者登记等待并离开就绪队列，最终字节验证先后顺序与两次更新。 | [实现 · tests/d52][src10] |
| `node tests/run-scenarios.mjs d53-busy-cli` | 八核保持可运行负载，在完整网关完成八个短命令。按请求标识配对提交、进入与归属核，报告耗时和分布。 | [实现 · tests/host/agents/worker-toolbox.mjs][src11] |
| `node tests/run-scenarios.mjs d53-busy-dispatch` | 八核有工作时提交 32 个可移动载体，记录每核进入次数和每次时延。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-busy-tool` | 八核全忙时提交 32 个带活动身份的真实工具调用，核对请求标识、进入次数、各核分布与 p99。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-gateway-delivery` | 同一轮提交两份消息，以固定模型交付顺序核对两个会话的回复、四份附件与生成文件的逐字节导出，以及 quit。 | [实现 · tests/host/agents/worker-toolbox.mjs][src11] |
| `node tests/run-scenarios.mjs d53-gateway-delivery-peer` | 并发交付四份文件任务，在独立 WebSocket 会话逐条核对文件列表，并比对两个会话的终稿顺序、导出全部文件。 | [实现 · tests/host/agents/worker-toolbox.mjs][src11] |
| `node tests/run-scenarios.mjs d53-gateway-files` | 执行文件工具回合并检查答复与产物，读取产物核对阻塞时间与其他会话的进展。 | [实现 · tests/host/agents/worker-toolbox.mjs][src11] |
| `node tests/run-scenarios.mjs d53-gateway-idle` | 网关空闲时采集串口读取与无关唤醒次数，结束会话。 | [实现 · tests/host/agents/worker-toolbox.mjs][src11] |
| `node tests/run-scenarios.mjs d53-linux-dontneed` | 释放匿名页后逐页读回零。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-linux-faults-1` | 1 个线程首次写入各自的匿名页，核对内容并记录总操作数与耗时。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-linux-faults-2` | 2 个线程首次写入各自的匿名页，核对内容并记录总操作数与耗时。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-linux-faults-4` | 4 个线程首次写入各自的匿名页，核对内容并记录总操作数与耗时。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-linux-faults-8` | 8 个线程首次写入各自的匿名页，核对内容并记录总操作数与耗时。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-linux-file-read` | 一次 read 读取普通文件的 1 MiB，校验长度与内容。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-linux-file-write` | 一次 write 写入 1 MiB，重新打开并校验长度与内容。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-linux-fork-cow` | 多线程父进程 fork 后，两侧修改私有页并分别核对内容，采集重复写缺页与 PCID 刷新数。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-linux-map-1g` | 映射 1 GiB 匿名私有内存，逐页写入并全部读回。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-linux-map-64m` | 映射 64 MiB 匿名私有内存，逐页写入并全部读回。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-linux-map-changes` | 多线程进程执行 mmap、munmap、mprotect，分别记录停组次数与时长。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-linux-mixed` | 并发执行文件读写、futex 等待和映射变更，核对结果。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-linux-pipe-writev` | 并发 writev 写同一管道，逐条核对消息完整性。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-linux-stack-4m` | 递归触及 4 MiB 栈，核对返回值与退出状态。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-linux-syscalls-1` | 1 个线程反复调用 getppid，核对返回值并记录总操作数与耗时。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-linux-syscalls-2` | 2 个线程反复调用 getppid，核对返回值并记录总操作数与耗时。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-linux-syscalls-4` | 4 个线程反复调用 getppid，核对返回值并记录总操作数与耗时。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-linux-syscalls-8` | 8 个线程反复调用 getppid，核对返回值并记录总操作数与耗时。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-linux-thread-exit` | 等待各子线程退出，记录线程退出时创建的结果对象数。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-linux-tlb-visible` | 两核线程在同步后读写同一合法新映射，校验新内容。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-linux-unmap-1g` | 解除 1 GiB 映射，记录时间、INVPCID 指令数和整体失效数。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-linux-yield` | 记录 sched_yield 返回值和 errno，与宿主比较。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-lock-release` | 持锁期间提交 32 次同核载体，逐次核对进入次数并记录放锁到进入的时长与目标核 steal。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-manifest-1000` | 在内存连续发布 1000 个版本，读取最新版本，核对修订号及八页的最后写入值，报告读取耗时。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-manifest-10000` | 在内存连续发布 10000 个版本，读取最新版本，核对修订号及八页的最后写入值，报告读取耗时。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-model-delta` | 对相同提供方的三个文本增量与结束用量逐块取 SHA-256，核对边界、顺序和内容。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-net-block` | 无损 TCP 回显逐字节核对 1 MiB，同时完成 128 对块读写和 16 次就绪通知。记录重传次数，0 为有效读数。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-net-block-loss` | 同一负载用单项配置 `netstack.drop_every=50` 注入丢包。核对完整回显、实际丢段和重传。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-observe-events` | 观察一个活动，另一个活动作 20 次转换并投递 10 条无关事件；核对真实订阅唤醒、伪订阅中断及状态通知顺序。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-publish-1024` | 修改 1024 个逻辑页中的一页，核对新旧内容并采集发布时长、遍历页数和拷贝字节。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-publish-16384` | 修改 16384 个逻辑页中的一页，核对新旧内容并采集发布时长、遍历页数和拷贝字节。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-publish-262144` | 修改 262144 个逻辑页中的一页，核对新旧内容并采集发布时长、遍历页数和拷贝字节。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-stream-builtin` | 用 `register_call` 注册接收并持有 `Call` 的处理器，核对 16 次调用的参数与返回值。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-stream-builtin-word` | 用 `register_word_call` 注册同步处理器，核对相同输入，结果经借用的寄存器槽写回。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-stream-clean-edge` | 同一输入区域先作跨页只读，再过预连或延后连接的边界；两路分别与整份预期字节比较。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-stream-const-read` | 以固定偏移跨页读取非对齐字，逐字节核对输出。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-stream-const-write` | 以固定偏移跨页写入非对齐字，逐字节核对整个区域。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-stream-indexed` | 以寄存器偏移跨页写读，核对区域、复制结果与相邻字节。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-stream-region-call` | 子接口跨页写数据，调用者返回后读回并与完整参考区域比较。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-stream-region-edge` | 在相同输入上分别预连和延后连接片段边界，核对两个完整区域的结果。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-timeline-10` | 以 10 条真实历史构建门面投影，逐条与内存版本对照，记录拷贝字节。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-timeline-100` | 以 100 条真实历史构建门面投影，逐条与内存版本对照，记录拷贝字节。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-timeline-1000` | 以 1000 条真实历史构建门面投影，逐条与内存版本对照，记录拷贝字节。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-trace-memory` | 核对万身份 full、8 核、1024 MiB 回放的逐时点内存样本和运行状态。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-transfer-bytes` | 来宾确认已关闭程序流计时，反汇编本次 ELF 的转移函数，记录实际字节指纹与 rdtsc 指令数。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-wake-10` | 向同一 owner 发 10 条编号消息，核对全部接收一次并逐条记录收发时间。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-wake-100` | 向同一 owner 发 100 条编号消息，核对全部接收一次并逐条记录收发时间。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-wal-trace` | 从完整网关原始轨迹核对 组结束、事件内容及通知顺序，列出同核重叠、组内迁核及缺失读数。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs d53-websocket-waiters` | 读完整网关的原始快照，在第 10000 轮逐连接核对读等待者数及连接清单。 | [实现 · tests/d53][src12] |
| `node tests/run-scenarios.mjs delegation-reply-versions` | 两个开放出口先后唤醒同一委托，相同答复只出现一次，改文沿用回复对象并增加版本，点击产生独立回复。 | [实现 · tests/scenarios/delegation-reply-versions.mjs][src13] |
| `node tests/run-scenarios.mjs design-binding-repair` | 在宿主驱动真实程序流，检查补写出口、跨环境补接口、嵌套补区域的活动与帧，以及试运行写入的隔离。 | [实现 · tests/scenarios/design-binding-repair.mjs][src14] |
| `node tests/run-scenarios.mjs design-identity-activity` | 用生产服务核对身份与级联删除、索引唤醒、收件顺序、等待、取消、上下文派生和故障后新建区域。设备用例检查驱动收到的对象、调用者和参数，并核对成功与失败两种返回。 | [实现 · tests/scenarios/design-identity-activity.mjs][src15] |
| `node tests/run-scenarios.mjs design-stream-edits` | 在真实边表上排队五种编辑，核对边界前后及拒绝时的状态。在宿主运行翻译后的回跳检查点及重绑定代码。 | [实现 · tests/scenarios/design-stream-edits.mjs][src16] |
| `node tests/run-scenarios.mjs dispatch-1cpu` | QEMU 1 核。核对实际派发核、等待与恢复顺序。 | [实现 · components/activity][src0] |
| `node tests/run-scenarios.mjs dispatch-2cpu` | QEMU 2 核。核对实际派发核、等待与恢复顺序。 | [实现 · components/activity][src0] |
| `node tests/run-scenarios.mjs dispatch-4cpu` | QEMU 4 核。核对实际派发核、等待与恢复顺序。 | [实现 · components/activity][src0] |
| `node tests/run-scenarios.mjs dispatch-8cpu` | QEMU 8 核。核对实际派发核、等待与恢复顺序。 | [实现 · components/activity][src0] |
| `node tests/run-scenarios.mjs dispatch-smp` | 至少两个 CPU 实际派发活动。等待者只在依赖完成并解除等待后才再次运行。 | [实现 · tests/scenarios/dispatch-smp.mjs][src17] |
| `node tests/run-scenarios.mjs domain-basic` | 核对 ring 3 往返、补页续行、浮点状态、页权限、同址隔离、抢占及三个正耗时。 | [实现 · tests/scenarios/domain-basic.mjs][src18] |
| `node tests/run-scenarios.mjs domain-shared-exec` | 32 个地址空间共享执行页，核对物理帧占用差、写故障及最后的引用释放。 | [实现 · tests/scenarios/domain-shared-exec.mjs][src19] |
| `node tests/run-scenarios.mjs domain-smp` | 三个远端核都观察到映射撤销，在另一核继续后读取新值，独立空间保留原值。 | [实现 · tests/scenarios/domain-smp.mjs][src20] |
| `node tests/run-scenarios.mjs domain-threads` | 四个核的参与、撤映射确认和缺页掩码均为 0xf，四份栈与 TLS 正确重映射。 | [实现 · tests/scenarios/domain-threads.mjs][src21] |
| `node tests/run-scenarios.mjs echo` | 消息唤醒休眠的 A，B 收到 A 的回信，串口按顺序出现回显和 `smoke: ok`。 | [实现 · tests/scenarios/echo.mjs][src22] |
| `node tests/run-scenarios.mjs environment-delete-boundary` | 提交后检查开放槽编号。运行时删除绑定区域，跨边界后在同一活动中暂停，重绑定原槽后从 7 算到 42。 | [实现 · tests/scenarios/environment-delete-boundary.mjs][src23] |
| `node tests/run-scenarios.mjs fragment` | 手写原生片段返回约定出口。捕获除零偏移后，在同次启动中重跑正常片段。 | [实现 · tests/scenarios/fragment.mjs][src24] |
| `node tests/run-scenarios.mjs gateway-replay` | 同一会话写入 1,000 行原文、交接和输出。逐版本独立解码卷记录和固定输出版本，与浏览器快照逐项比较，报告每行的写入耗时。冒烟可设 AGENT_OS_INCREMENTAL_ROWS=9。 | [实现 · tests/scenarios/gateway-replay.mjs][src25] |
| `node tests/run-scenarios.mjs harness-model` | 两次唤醒产生五轮请求。工具结果带回正确 ID，模型读到一次调用错误并改正，最后返回完整回复。 | [实现 · tests/scenarios/harness-model.mjs][src26] |
| `node tests/run-scenarios.mjs heap-balance` | 8 个载体同步分配和释放十种大小的块，检查 80 块同时在用且各自内容完整，释放后活跃堆字节、帧字节与总占用回到分配前。 | [实现 · tests/scenarios/heap-balance.mjs][src27] |
| `node tests/run-scenarios.mjs http-server-capacity` | 16 个 WebSocket 分别回显，超额升级返回 503，普通 GET 返回 200。网关关闭空闲持久连接后，唯一的 HTTP 名额可再次使用。 | [实现 · tests/scenarios/http-server-capacity.mjs][src28] |
| `node tests/run-scenarios.mjs linux-busy-dispatch` | 目标核持续做用户态计算，另一核唤醒同一目标核上的线程 16 次，报告成功 futex 唤醒至开始运行的 p50、p99。 | [实现 · components/linux][src29] |
| `node tests/run-scenarios.mjs linux-busybox` | 静态 BusyBox 的 sh 在文件视图中运行 cat、wc、awk，逐项检查原文、四行和分组均值。 | [实现 · tests/scenarios/linux-busybox.mjs][src30] |
| `node tests/run-scenarios.mjs linux-closed-paths` | 核对封闭作业对未声明路径返回 ENOENT，同时保留已声明槽和本地创建的行为。 | [实现 · tests/scenarios/linux-closed-paths.mjs][src31] |
| `node tests/run-scenarios.mjs linux-exit-group` | 非主线程结束整个进程，比较输出和退出状态。 | [实现 · tests/scenarios/linux-exit-group.mjs][src32] |
| `node tests/run-scenarios.mjs linux-file-locks` | 核对 POSIX 和 OFD 记录锁的区间冲突、关闭释放、等待唤醒、中断与死锁，并验证 flock 独立仲裁。 | [实现 · tests/scenarios/linux-file-locks.mjs][src33] |
| `node tests/run-scenarios.mjs linux-file-sharing` | 子进程看见父进程尚未同步的写入，子进程回写后，父进程可从映射和文件描述符读到新值。 | [实现 · tests/scenarios/linux-file-sharing.mjs][src34] |
| `node tests/run-scenarios.mjs linux-file-windows` | 一个有界窗口转为共享并扩展后，同页的相邻窗口仍能独立发布，私有映射保留自己的值。 | [实现 · tests/scenarios/linux-file-windows.mjs][src35] |
| `node tests/run-scenarios.mjs linux-gnu-grep` | 动态 GNU grep 处理相同输入，字节及退出状态与宿主一致。 | [实现 · tests/scenarios/linux-gnu-grep.mjs][src36] |
| `node tests/run-scenarios.mjs linux-gnu-sed` | 动态 GNU sed 处理相同输入，字节及退出状态与宿主一致。 | [实现 · tests/scenarios/linux-gnu-sed.mjs][src37] |
| `node tests/run-scenarios.mjs linux-gnu-sort` | 动态 GNU sort 排序相同输入，字节及退出状态与宿主一致。 | [实现 · tests/scenarios/linux-gnu-sort.mjs][src38] |
| `node tests/run-scenarios.mjs linux-hello` | 当次汇编的静态 ELF 在 ring 3 写一行标准输出并退出，程序对象哈希与宿主一致。 | [实现 · tests/scenarios/linux-hello.mjs][src39] |
| `node tests/run-scenarios.mjs linux-libc` | 静态 C 程序读取 CSV，同一活动在补绑后重试原 open，从结果对象读回 A=3、B=6。 | [实现 · tests/scenarios/linux-libc.mjs][src40] |
| `node tests/run-scenarios.mjs linux-mapped` | 内核逐项核对共享映射各同步点的版本和内容、借用释放和抢占。 | [实现 · tests/scenarios/linux-mapped.mjs][src41] |
| `node tests/run-scenarios.mjs linux-memory-admission` | 4 GiB、8 个 vCPU 下运行 32 个 Linux 进程，将物理内存压到内核保留水位。核对 mmap 返回 ENOMEM、内核应急分配、31 个同伴的输出和 stdout 重试。 | [实现 · tests/scenarios/linux-memory-admission.mjs][src42] |
| `node tests/run-scenarios.mjs linux-named-interface` | QEMU 运行内置 CSV 程序。它用系统调用 `0x41534f53` 请求尚未绑定的 `clock`，补绑定后取得 U64，在 Ring 3 正常退出并写入两组均值。 | [实现 · tests/scenarios/linux-named-interface.mjs][src43] |
| `node tests/run-scenarios.mjs linux-null-bindings` | 核对派生、试运行和还原会继承空设备入口，已有用户绑定优先。 | [实现 · tests/scenarios/linux-null-bindings.mjs][src44] |
| `node tests/run-scenarios.mjs linux-null-device` | 原生 Linux 和来宾核对 /dev/null 的字符设备号、EOF、写入及定位返回值。 | [实现 · tests/scenarios/linux-null-device.mjs][src45] |
| `node tests/run-scenarios.mjs linux-pipe` | 进程信号、SIGPIPE、poll 就绪与挂断的输出及退出状态与宿主一致。 | [实现 · tests/scenarios/linux-pipe.mjs][src46] |
| `node tests/run-scenarios.mjs linux-pthreads` | futex、join 的结果与宿主一致，同一地址空间至少两个线程并行。 | [实现 · tests/scenarios/linux-pthreads.mjs][src47] |
| `node tests/run-scenarios.mjs linux-pty` | 原生 Linux 与来宾运行同一程序，核对伪终端行规程、前台进程组、控制终端解绑与挂断信号。 | [实现 · tests/scenarios/linux-pty.mjs][src48] |
| `node tests/run-scenarios.mjs linux-pty-namespace` | 核对派生、试运行和两次还原后的环境能独立打开编号 0 的终端，并保留用户已有设备绑定。 | [实现 · tests/scenarios/linux-pty-namespace.mjs][src49] |
| `node tests/run-scenarios.mjs linux-shell` | BusyBox sh 管道、重定向、替换、后台作业及 wait 的完整输出与宿主一致。 | [实现 · tests/scenarios/linux-shell.mjs][src50] |
| `node tests/run-scenarios.mjs linux-socket-rights` | 通过 Unix 流套接字传递打开的文件和伪终端，核对共享偏移、截断、CLOEXEC 与关闭后的回收。 | [实现 · tests/scenarios/linux-socket-rights.mjs][src51] |
| `node tests/run-scenarios.mjs linux-syscalls` | 两核线程同时执行 getpid、clock_gettime 与 futex，核对进程号、时钟单调性及值不匹配返回 EAGAIN，逐次报告耗时。 | [实现 · components/linux][src29] |
| `node tests/run-scenarios.mjs linux-vfs-sync` | 内核核对缓冲写入的提交、失败与取消回滚及 stdout 定时发布。 | [实现 · tests/scenarios/linux-vfs-sync.mjs][src52] |
| `node tests/run-scenarios.mjs linux-vm-exec` | 子进程写私有页后 exec 同一 ELF，旧映射应已拆除，父进程四页原数据完整；报告 exec 前驻留与 exec 后旧映射页数。 | [实现 · components/linux][src29] |
| `node tests/run-scenarios.mjs linux-vm-private` | fork 后子写、父读写、子再读，检查同一私有页的双向隔离。 | [实现 · components/linux][src29] |
| `node tests/run-scenarios.mjs linux-vm-protect` | 子进程对自己的只读映射写入得到 SIGSEGV；父进程把只读映射改回可写后读回新值。 | [实现 · components/linux][src29] |
| `node tests/run-scenarios.mjs linux-vm-shared` | fork 后按管道交接次序，父和子均可见另一方对 MAP_SHARED 页的写入。 | [实现 · components/linux][src29] |
| `node tests/run-scenarios.mjs linux-vm-smp-protect` | 同样的双核交接中，mprotect 只读返回后远端写须得到 SIGSEGV。 | [实现 · components/linux][src29] |
| `node tests/run-scenarios.mjs linux-vm-smp-region` | 通过文件绑定提供一页区域，写者修改 MAP_SHARED 的每个字节，另一核逐字节读回，报告实际两核编号。 | [实现 · components/linux][src29] |
| `node tests/run-scenarios.mjs linux-vm-smp-remap` | 依次解除并重新映射 1、8、64 页，两核逐字节比对新内容，报告每次 munmap 的纳秒数及页数。 | [实现 · components/linux][src29] |
| `node tests/run-scenarios.mjs linux-vm-smp-unmap` | 两个不同客户机 CPU 上的线程先读取同一测试页，解除映射返回后由远端线程读；父进程须同时收到远端就位字节和 SIGSEGV 终止状态。 | [实现 · components/linux][src29] |
| `node tests/run-scenarios.mjs linux-vm-sparse` | 256 页中只写 3 页，读回三处数据。用 mincore 报告驻留页数及其与触碰页数之比，无该统计时记原因。 | [实现 · components/linux][src29] |
| `node tests/run-scenarios.mjs linux-vm-unmap` | 子进程解除自己的映射后读，父进程从 wait 状态验证 SIGSEGV。 | [实现 · components/linux][src29] |
| `node tests/run-scenarios.mjs linux-vm-zero` | 逐字节检查匿名映射、新增 brk 页、ELF bss 和首次使用的栈页全零。 | [实现 · components/linux][src29] |
| `node tests/run-scenarios.mjs --timeout 180 m4-browser` | 无头 Firefox 发送消息、读取两根柱子、在展示中点击并截图，重连读取同一原消息的点击回复。 | [实现 · tests/scenarios/m4-browser.mjs][src53] |
| `node tests/run-scenarios.mjs --timeout 180 m4-browser-quiet` | 默认配置的 Firefox 核对柱图和点击答复，整题运行期 UART 至多两行，逐请求、交接和工具输出均判失败。默认关闭记录合入前可复现 Q056 基线失败。 | [实现 · tests/scenarios/m4-browser-quiet.mjs][src54] |
| `node tests/run-scenarios.mjs --timeout 180 m4-demo` | 连续两次从原请求转交到承接者，补程序流、读分类均值、发布展示并点击 A，原消息下收到对应回答。 | [实现 · tests/scenarios/m4-demo.mjs][src55] |
| `node tests/run-scenarios.mjs measure-echo` | 按事件 ID、原因、Agent 和活动还原两次唤醒的测量记录。运行期间发出第二条消息，各 CPU 零丢样。 | [实现 · tests/scenarios/measure-echo.mjs][src56] |
| `node tests/run-scenarios.mjs memory-bytes` | 内核缓冲区和 Linux ELF 都逐字节核对填充、复制及前后哨兵，覆盖 0、1、63、64、4095、4096、65537、2 MiB 和四组页内偏移。Linux 还通过管道往返同一数据，与宿主运行同一 ELF 的输出对照。 | [实现 · tests/scenarios/memory-bytes.mjs][src57] |
| `node tests/run-scenarios.mjs model-burst-1024` | QEMU。1,024 位调用者同批提交，核对全部准入、完成、逐调用者回复和用量。客户机新建连接数和提供方观察到的同时连接数均至多 16。 | [实现 · tests/scenarios/model-burst-1024.mjs][src58] |
| `node tests/run-scenarios.mjs model-history` | 同一会话四次真实模型提交。固定提供方对原始 HTTP 请求体取 SHA-256，逐轮核对从完整历史独立编码的摘要。 | [实现 · tests/scenarios/model-history.mjs][src59] |
| `node tests/run-scenarios.mjs model-https` | TLS 代理转发四次请求。先核对独立 Agent 的成功对照，再核对另一 Agent 经 429、断流后恢复，仅记最终用量。 | [实现 · tests/scenarios/model-https.mjs][src60] |
| `node tests/run-scenarios.mjs model-idle-pool` | 宿主。两个提供方分别受自身的空闲连接上限和到期时刻约束，检查复用、实际释放以及另一提供方的连接。 | [实现 · tests/scenarios/model-idle-pool.mjs][src61] |
| `node tests/run-scenarios.mjs model-io` | 收到限流和断流后，以原提示和缓存键重试。最终上下文仅含完整回复，按该 Agent 计一次用量。 | [实现 · tests/scenarios/model-io.mjs][src62] |
| `node tests/run-scenarios.mjs model-large` | 固定提供方从 TCP 收满 512 KiB 请求体，与独立生成的全部字节比长度和 SHA-256。客户机提交至答复耗时只报告。 | [实现 · tests/scenarios/model-large.mjs][src63] |
| `node tests/run-scenarios.mjs model-provider-pause` | QEMU。本地 HTTPS 提供方对首个请求返回 Retry-After 为 1 的 429。在途上限为 1，提供方整秒内没有新请求，随后按 0、0、1、2、3 的接收次序完成四个请求。 | [实现 · tests/scenarios/model-provider-pause.mjs][src64] |
| `node tests/run-scenarios.mjs model-rate-windows` | 宿主。用生产调度器与可控时钟检查整队暂停、恢复 FIFO 及按请求数和实际报告的 token 数分别限流。 | [实现 · tests/scenarios/model-rate-windows.mjs][src65] |
| `node tests/run-scenarios.mjs --timeout 120 --config "$provider_conf" model-real` | 真实 HTTPS 提供方给出非空回复，完成后该 Agent 有正的输出用量。配置变量及浏览器步骤见 [M3 手册](M3.md)。 | [实现 · tests/scenarios/model-real.mjs][src66] |
| `node tests/run-scenarios.mjs model-streams` | 提供方等 128 个不同请求到齐才开始响应，每条流须完整返回自己的答案。报告每条流在客户机的提交与取结果累计时间、总历时及 p50/p99，共享推进耗时单列。 | [实现 · tests/scenarios/model-streams.mjs][src67] |
| `node tests/run-scenarios.mjs net-http-ws` | GET 返回约定媒体类型和正文，WebSocket 原样回显带随机标记的 UTF-8 消息。 | [实现 · tests/scenarios/net-http-ws.mjs][src68] |
| `node tests/run-scenarios.mjs net-model-http` | 模拟提供方发送两段随机文本，客户机按序收到各增量、停止原因、一次用量及 SSE 终止符。 | [实现 · tests/scenarios/net-model-http.mjs][src69] |
| `node tests/run-scenarios.mjs q2-delivery-1cpu` | QEMU 1 核。按发布组验证每个收件人的唤醒序列和次数。 | [实现 · components/activity][src0] |
| `node tests/run-scenarios.mjs q2-delivery-2cpu` | QEMU 2 核。按发布组验证每个收件人的唤醒序列和次数。 | [实现 · components/activity][src0] |
| `node tests/run-scenarios.mjs q2-delivery-4cpu` | QEMU 4 核。按发布组验证每个收件人的唤醒序列和次数。 | [实现 · components/activity][src0] |
| `node tests/run-scenarios.mjs q2-delivery-8cpu` | QEMU 8 核。按发布组验证每个收件人的唤醒序列和次数。 | [实现 · components/activity][src0] |
| `node tests/run-scenarios.mjs q2-trace-wakes` | QEMU 8 核。读取 Q1_WAKE_TRACE，对两组整组回放逐轮核对收件 Agent、触发 ID 与唯一性，统计计划外唤醒。 | [实现 · tests/scenarios/q2-trace-wakes.mjs][src70] |
| `node tests/run-scenarios.mjs quiet-uart` | 测量关闭，同一内核、空卷分别从网关完成 1 题和 16 题的管家、路由、worker 及 shell 全路径。按原始 UART 字节计数，启动与关机行数各自须相等，运行期每题只接受一次可选的 collection begin ID 和 end ID，列出越限或路径记录的前缀与次数。 | [实现 · tests/scenarios/quiet-uart.mjs][src71] |
| `node tests/run-scenarios.mjs ready-fifo` | 单核上依次唤醒 8 个已等待的活动，核对实际 Harness 开始次序与逐次就绪次序。 | [实现 · tests/scenarios/ready-fifo.mjs][src72] |
| `node tests/run-scenarios.mjs review-03` | 审查 3：公共程序入口分别创建 builtin 和流活动，并由正确的执行器给出结果。 | [实现 · tests/review.mjs][src73] |
| `node tests/run-scenarios.mjs review-04` | 审查 4：从环境和程序流发布的语义事件均能裁决或带标记投递。 | [实现 · tests/review.mjs][src73] |
| `node tests/run-scenarios.mjs review-05` | 审查 5：三种订阅创建和删除路径各发一次对象变化，索引随提交更新。 | [实现 · tests/review.mjs][src73] |
| `node tests/run-scenarios.mjs review-06` | 审查 6：等待者可换出，另一 Agent 在冲突期间完成，恢复者取回原内容。 | [实现 · tests/review.mjs][src73] |
| `node tests/run-scenarios.mjs review-07` | 审查 7：一次模型唤醒未结束时同一上下文又来一条消息，两个活动各自回复原文。 | [实现 · tests/scenarios/review-07.mjs][src74] |
| `node tests/run-scenarios.mjs review-08` | 审查 8：四核四次贯穿例子都从原指令和原参数续行，测量能配对跨核补绑和重试。 | [实现 · tests/scenarios/review-08.mjs][src75] |
| `node tests/run-scenarios.mjs review-09` | 审查 9：四种实现者被删除后当前与待生效绑定均重新开放，恢复后访问报告原槽缺失。 | [实现 · tests/review.mjs][src73] |
| `node tests/run-scenarios.mjs review-10` | 审查 10：展示、模型与流按同名接口调用三种绑定实现，对相同参数得到相同结果。 | [实现 · tests/review.mjs][src73] |
| `node tests/run-scenarios.mjs review-11` | 审查 11：从已登记的工具定义完成替代片段修复、多值回复及区域采样。 | [实现 · tests/review.mjs][src73] |
| `node tests/run-scenarios.mjs review-12` | 审查 12：检查点只恢复原位置，排队的边与绑定只在真实出口提交一次。 | [实现 · tests/review.mjs][src73] |
| `node tests/run-scenarios.mjs review-13` | 审查 13：跳过写入不产生版本或变化通知；经别名的真实写入提交一次。 | [实现 · tests/review.mjs][src73] |
| `node tests/run-scenarios.mjs review-14` | 审查 14：从 Cargo 元数据检查所有系统 Agent 实现的正常依赖。 | [实现 · agents][src76] |
| `node tests/run-scenarios.mjs review-15` | 审查 15：等待图指向实际模型请求，慢速响应期间活动不被反复派发。 | [实现 · tests/review.mjs][src73] |
| `node tests/run-scenarios.mjs review-16` | 审查 16：断流重试撤回局部输出，另一写入者的提交和最终完整回复都保留。 | [实现 · tests/review.mjs][src73] |
| `node tests/run-scenarios.mjs review-17` | 审查 17：连续两次追加，各次的两个订阅者均收到正确来源的同一增长事件。 | [实现 · tests/review.mjs][src73] |
| `node tests/run-scenarios.mjs review-19` | 审查 19：模型收到删除槽后的有效工具与环境中的原参数说明。 | [实现 · runtime/harness][src77] |
| `node tests/run-scenarios.mjs sched-policy` | 同一四核负载分别用 FIFO 和策略调度，依赖链的完成次序合法且链尾在策略下更早完成。 | [实现 · tests/scenarios/sched-policy.mjs][src78] |
| `node tests/run-scenarios.mjs semantic-subscribe` | 三批事件分别覆盖拒绝、模型失败、超时。核对普通和语义订阅的唤醒次数及未判断标记。 | [实现 · tests/scenarios/semantic-subscribe.mjs][src79] |
| `node tests/run-scenarios.mjs session-versions-32` | 单次启动在 8 核上并发推进 32 个会话三步。逐会话核对初值、每次发布的修订号、17 个字和帧总和。 | [实现 · tests/scenarios/session-versions-32.mjs][src80] |
| `node tests/run-scenarios.mjs session-versions-64` | 同一验收扩大到 64 个会话，核对每步的独立身份、版本、字节和帧。 | [实现 · tests/scenarios/session-versions-64.mjs][src81] |
| `node tests/run-scenarios.mjs smp` | 同一次启动中执行载体分别在 CPU 0、1、2、3 上运行。 | [实现 · tests/scenarios/smp.mjs][src82] |
| `node tests/run-scenarios.mjs store-commit-timers` | 三核更新内存对象，第 4 核检查八个不同工具定时器各唤醒一次，且唤醒时钟不早于各自期限，报告迟到 p50、p99。 | [实现 · tests/scenarios/store-commit-timers.mjs][src83] |
| `node tests/run-scenarios.mjs stream-checkpoint` | 单核长循环遇定时器在检查点让出，另一活动完成，循环从原帧、原指令继续。 | [实现 · tests/scenarios/stream-checkpoint.mjs][src84] |
| `node tests/run-scenarios.mjs stream-edit-order` | 8 个并发写者分别编辑共享流的 8 个出口及各自的私有流。按追加、替换、重定向逐阶段核对所有目标，检查共享流和八个私有流的身份。 | [实现 · tests/scenarios/stream-edit-order.mjs][src85] |
| `node tests/run-scenarios.mjs stream-example` | 关联补片段、补环境、迭代边界换版及报告。核对分组计数、均值和两次等待对应的测量。 | [实现 · tests/scenarios/stream-example.mjs][src86] |
| `node tests/run-scenarios.mjs stream-runtime` | 同一活动先后记录代码缺失、除零和结束，恢复保留的分子，结果等于 4。 | [实现 · tests/scenarios/stream-runtime.mjs][src87] |
| `node tests/run-scenarios.mjs stream-tools` | 仅通过命名内核调用补边、绑定 double 并重做原指令。前缀执行一次，读回 42，每次调用有归属正确的测量。 | [实现 · tests/scenarios/stream-tools.mjs][src88] |
| `node tests/run-scenarios.mjs stream-trial` | 副本从相同帧和区域启动，试运行写入隔离。提交修改后主流在下一边界使用新版本。 | [实现 · tests/scenarios/stream-trial.mjs][src89] |
| `node tests/run-scenarios.mjs tcp-client` | 客户机连接宿主服务，收到 HTTP 200，宿主收到一条内容为 tcp 的流式请求。 | [实现 · tests/scenarios/tcp-client.mjs][src90] |
| `node tests/run-scenarios.mjs tcp-echo-1024` | QEMU。客户机建立全部 1,024 条 TCP 连接，每条连接向宿主回环服务发送各自的字节序列。预热后每条连接再读回至少 1 KiB，逐字节与发送值核对。 | [实现 · tests/scenarios/tcp-echo-1024.mjs][src91] |
| `node tests/run-scenarios.mjs tcp-server` | 宿主向客户机发 `host ping`，读回完整的 `guest pong`，并回送确认字节。 | [实现 · tests/scenarios/tcp-server.mjs][src92] |
| `node tests/run-scenarios.mjs tls-client` | 受信证书完成 HTTPS 并读回正文，错误主机名和过期证书分别被客户机拒绝。 | [实现 · tests/scenarios/tls-client.mjs][src93] |
| `node tests/run-scenarios.mjs tls-echo-1024` | QEMU。1,024 条连接全部完成可信 TLS 握手。预热后每条连接再读回至少 1 KiB，逐字节核对，最后从串口核对最小、最大和总字节数。 | [实现 · tests/scenarios/tls-echo-1024.mjs][src94] |
| `node tests/run-scenarios.mjs tls-proxy` | 客户机信任临时 CA，隔着 TLS 代理收到两段模拟回复、6 个 token 的用量和结束标记。 | [实现 · tests/scenarios/tls-proxy.mjs][src95] |
| `node tests/run-scenarios.mjs tool-bind-open` | 缺失文件在补绑前不出现在目录中。补绑后原活动继续并读出指定字节，同时核对拒绝后再打开与显式声明的开放槽。 | [实现 · tests/scenarios/tool-bind-open.mjs][src96] |
| `node tests/run-scenarios.mjs tool-cancel` | 启动长后台作业。shell_cancel 和随后的 shell_output(wait=true) 都返回原活动 ID 与 cancelled。 | [实现 · tests/host/agents/worker-toolbox.mjs][src11] |
| `node tests/run-scenarios.mjs tool-carrier-capacity` | 外部工作占满普通载体时，工具提交在释放前的 12 ms 内保持重试计数，释放后闭包执行一次。 | [实现 · tests/scenarios/tool-carrier-capacity.mjs][src97] |
| `node tests/run-scenarios.mjs tool-deadline` | 前台等待 1 ms 后返回 running 和活动 ID，随后 shell_output(wait=true) 从原活动读回完整输出及成功退出码。 | [实现 · tests/host/agents/worker-toolbox.mjs][src11] |
| `node tests/run-scenarios.mjs tool-delegation-cleanup` | 两个后台作业在委托内均为 running。网页收到交付后，在同一次启动中查询这两个 ID，须在 180 秒作业寿命内看到取消或已回收。 | [实现 · tests/host/agents/worker-toolbox.mjs][src11] |
| `node tests/run-scenarios.mjs tool-file-pages` | 跨回合覆盖文件后读完原版本，核对新版本逻辑长度、缺失路径绑定与权限撤销。旧页凭据在撤销后读取失败。 | [实现 · tests/scenarios/tool-file-pages.mjs][src98] |
| `node tests/run-scenarios.mjs tool-job-lifetime` | 同一委托先后启动长前台、后台作业。前台等待 1 ms 后仍在运行。后台到默认 60 秒上限时，两个原活动均已 timed_out，最后一次前台读取无需等待。 | [实现 · tests/host/agents/worker-toolbox.mjs][src11] |
| `node tests/run-scenarios.mjs tool-late-path` | shell 打印前缀后访问动态缺失路径，绑定输入再继续。核对原活动 ID、前后缀与输入字节各一次。 | [实现 · tests/host/agents/worker-toolbox.mjs][src11] |
| `node tests/run-scenarios.mjs tool-long-output` | 从网关委托实际命令输出 32 KiB，沿同一活动按游标取完并逐字节核对。报告 shell 调用、全部工具调用和模型调用次数。 | [实现 · tests/scenarios/tool-long-output.mjs][src99] |
| `node tests/run-scenarios.mjs tool-private-file` | 两个并发承接者在私有环境中各用一次 file_write 新建同名文件，读回各自的 UTF-8 字节。 | [实现 · tests/host/agents/worker-toolbox.mjs][src11] |
| `node tests/run-scenarios.mjs tool-short` | 网页网关 → 固定提供方 → 承接者。前台短命令一次返回完整 stdout/stderr、退出码与字节数。 | [实现 · tests/host/agents/worker-toolbox.mjs][src11] |
| `node tests/run-scenarios.mjs tool-timers` | 4 个 Agent 各等待两次，每次到期只有一次领取，输出 8 个到期至领取耗时及其分布。 | [实现 · tests/scenarios/tool-timers.mjs][src100] |
| `node tests/run-scenarios.mjs transport-audit` | 逐项核对宿主 TCP 服务端的小包合并策略，列出仍启用的接受端与源码位置。 | [实现 · tests/scenarios/transport-audit.mjs][src101] |
| `node tests/run-scenarios.mjs web-echo` | 主机经网页网关发送带标记的原消息，用同一对话、原消息和活动串起输入、唤醒与回显。 | [实现 · tests/scenarios/web-echo.mjs][src102] |
| `node tests/run-scenarios.mjs --sparse web-gateway` | Firefox 在发行内核页面连续发送两条消息。固定模型通过 `shell_run` 计算两数之和、读取缺失文件。逐条核对 Linux 退出码、工具输出和对应原消息下的可见回复。宿主需要 Firefox、geckodriver 和静态 `/bin/busybox`。 | [实现 · tests/scenarios/web-gateway.mjs][src103] |
| `node tests/run-scenarios.mjs --sparse --config /path/to/model-real.conf web-gateway-real` | Firefox 通过发行内核发起小对话，在原消息下核对配置的模型是否回复本次生成的标记。 | [实现 · tests/scenarios/web-gateway-real.mjs][src104] |
| `node tests/run-scenarios.mjs web-model` | 从网页发消息，模拟模型根据实际缺失摘要先补代码再补区域。原活动读回 41，同一原消息显示中间版本及最终回复。 | [实现 · tests/scenarios/web-model.mjs][src105] |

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
