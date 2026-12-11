# T0427 航空题 128 路交付故障定位

E1 的 `aimo-airline-departures`、Mode A 在两种延迟条件下，最早可证实的偏差都发生在 **Linux 对照端收取交付声明**时。CLI 已返回 `complete`，采集器随后读取会话工作目录中的 `.declared-output`，得到 `FileNotFoundError`。此时采集器尚未打包交付，原判也尚未收到这些会话的输入。

| E1 条件 | 网关交付并通过原判 | Linux 交付并通过原判 | 出现缺件的 Linux 配置 | 缺件会话编号（从 0 起） |
| --- | ---: | ---: | --- | --- |
| `none` | 128/128 | 1009/1024 | `128-claude-off-default-terminal-mix` | 1, 4, 12, 14, 30, 36, 50, 52, 65, 66, 73, 81, 91, 100, 121 |
| `uniform` | 128/128 | 1023/1024 | `128-claude-on-default-terminal-mix` | 105 |

Linux 每个条件含 8 种配置，每种各跑 128 个会话。两组中所有已交付的 Linux 答案摘要均与网关一致。网关交付包为 19,066 字节，SHA-256 为 `a6e76cffb18ec3852335e3b30a62f57576e3188274af9950b79e348f56870b01`。两侧采集步骤和网关评分步骤均返回 0，Linux 评分步骤返回 1。Linux 原判统计里，两组的 `first_failed` 和 `rechecked` 都是 0。16 条缺件记录的 `sha256`、`first`、`recheck` 均为空。

## Linux 交付和超时记录

1. 两个受影响配置的模型代理各完成 640/640 次调用。对每个缺件会话，代理也走完逻辑轮次 0–4，发出四次 Bash 工具调用和最终回复。每一轮内，代理向成功与缺件会话发出的响应字节摘要相同。`linux-wire-counts.json` 的 `missing_model_calls` 统计缺少会话级计数字段的行数，两组分别为 15 和 1。代理日志记录了每路的五次调用。
2. 登记计划在第 0 轮声明 `/app/airline_analysis.py` 和 `/app/results.txt`。封存版本的 `tools/linux-ext/terminal_bundles.py` 第 79–83 行生成写声明的语句。`tools/linux-ext/bench.py` 第 370–387 行先检查 CLI 退出码和最终文本，再读声明，最后才打包工作区。16 个异常行均止于第 377 行。失败会话的 Bash 返回内容、退出码和临时工作区没有进入封存件，无法据此确定声明为什么缺失，也无法判定两个目标文件当时是否存在。
3. 两组的单元时限都是 7200 秒，无进展时限 1800 秒。网关未设独立会话时限，Linux 的有效会话时限为 7200 秒。已执行的航空题原判记录给出的检查时限为 180 秒。两个受影响的 Linux 来宾均以 0 退出，控制台分别在启动后 35.18 秒和 52.12 秒记录正常关机。主机干扰确有记录，`none` 命中 `timing-core-busy` 和 `host-load1`，`uniform` 命中 `timing-core-busy`。Linux 计时核的外部忙碌占比分别为 65.06% 和 72.02%。这些指标不能确定单路声明缺失的原因。

## E6 model-io 128 路对照

E6 比较网关 model-io 的 `on` 和 `off`。按会话编号核对 5 个任务、每任务 2 次重复，共 10 个配对。20 个运行组的 2,560 路全部完成并交付，1,280 对同编号答案的摘要全部相同。没有出现 E1 的交付缺失现象。

航空题两次重复的开关两侧均为 128/128 原判通过，答案摘要与 E1 相同。第一次的 `on` 命中 `host-load1`，第二次两侧均命中 `timing-core-busy` 和 `host-load1`，因此两个配对都没有可用的速度比。E6 的 512 个首次原判失败全部来自 `cancel-async-tasks`，这 512 路都有交付和原判结果。

## 原件与离线验证

归档父目录为 `gpusrv62:/data/agent-os-results/`，运行前缀为 `t0427-656bdf9558-20261210T185223Z-aeb39b6f14`。单元根目录按 `<前缀>-e1-<单元名>-r01/E1/<单元名>/` 或对应的 `e6`、`E6` 组成。E1 单元名为 `aimo-airline-departures-A-128-{none,uniform}-1`。两份 E1 的 `capture-seal.json` 文件摘要均与各自 `phase.json` 的 `seal_sha256` 一致。以下路径均相对于单元根目录。

| 核对内容 | 原件 |
| --- | --- |
| E1 网关交付、首次原判、分步退出码 | `raw/pair/data/gateway/capture.json`、`pair/data/gateway/trial.json`、其行内的 `check_record`、`pair/data/steps.json` |
| E1 Linux 采集与模型调用 | `raw/pair/data/linux/round-1/guest/cells/<配置>/` 下的 `raw/<配置>.json`、`provider.json`、`delay.jsonl`、`linux-wire-counts.json`、`console.log` 和 `guest-exit` |
| E1 Linux 原判和时限、干扰 | `pair/data/linux/round-1/checks/<配置>/<编号>/check.json`、`pair/data/linux/series.json`、`pair/data/time-limits.json`、`pair/data/timing.json`、`pair/load.json`。单元及无进展时限见 Lineage 索引 `experiment-results/t0427/t0427-656bdf9558-20261210T185223Z/union/attempts.csv` |
| E6 逐路交付、原判及计时资格 | `raw/<on或off>/data/capture.json`、`<on或off>/data/trial.json`、`<on或off>/load.json` 和单元 `result.json` |

离线功能验证使用采集工具提交 `eb39b6f14147f8e50d75c7d3d1733724f56f38dc` 的 `q1.grading`。在两种条件下分别取受影响配置的 0 号成功会话，从封存交付字节重算摘要，并用 `outcome` 读回原判，均为 4 项通过。再取 `none` 的 1 号和 `uniform` 的 105 号，向 `assess` 提供封存记录对应的空交付，在内存中截获评分记录。两条记录逐字段吻合，原判入口调用次数均为 0。验证只涉及已封存的数据和评分函数。
