"""Release performance cases. Field order is the binary measurement ABI."""
from dataclasses import dataclass
from fractions import Fraction


@dataclass(frozen=True)
class Rule:
    field: str
    stat: str
    op: str
    limit: int | Fraction
    reference: str = ""
    floor: str = ""


def limit(field, value, stat="p50", floor=""):
    return Rule(field, stat, "<=", value, floor=floor)


def ratio(field, reference, factor, stat="p50", op="<="):
    return Rule(field, stat, op, Fraction(factor), reference)


def all_equal(field, value):
    return Rule(field, "each", "=", value)


def zero(*fields):
    return tuple(all_equal(field, 0) for field in fields)


def at_least(field, value):
    return Rule(field, "min", ">=", value)


@dataclass(frozen=True)
class Case:
    name: str
    target: str
    rules: tuple = ()
    observe: tuple = ()
    setup: str = ""
    end_to_end: bool = False
    peer: str = ""
    host_fields: tuple = ()

    @property
    def entry(self):
        return "boot" if self.name == "boot" else "m8-" + self.name

    @property
    def fields(self):
        fields = [key for r in self.rules for key in (r.field, r.reference) if key]
        return tuple(dict.fromkeys([*fields, *self.observe]))

    @property
    def guest_fields(self):
        return tuple(key for key in self.fields if key not in self.host_fields)


CASES = {c.name: c for c in (
    Case("floor-vmexit", "硬件下限 · CPUID 引起的一次 VM exit", observe=("exit_ns",)),
    Case("floor-ipi", "硬件下限 · 空 IPI 往返", observe=("roundtrip_ns",)),
    Case("floor-virtio", "硬件下限 · 一次空 virtio 通知", observe=("notify_ns",)),
    Case("switch", "基座 · 同核协作切换及不切换的中断", (
        limit("switch_ns", 100), limit("switch_ns", 300, "p99"), *zero("no_switch_fpu_saves"))),
    Case("idle", "基座 · 空闲核无截止时间时的一秒窗口", (limit("timer_irqs", 2, "max"),),
         setup="idle_ms=1000 deadlines=0", end_to_end=True),
    Case("invalidate", "基座 · 发布 1,000 个片段的跨核失效", (
        limit("invalidations", 10, "max"), *zero("unrelated_cpu_nmis")), setup="fragments=1000"),
    Case("halt", "基座 · 唤醒已 halt 的核", (limit("wake_ns", 15_000), limit("wake_ns", 100_000, "p99"))),
    Case("heap", "基座 · 本核堆分配和释放、碎片化大块分配", (
        limit("alloc_free_ns", 30), all_equal("large_alloc_ok", 1)), setup="free_percent=25 request_denominator=8 fragmented=1"),
    Case("virtio", "基座 · 512 KiB 上传及块盘、网卡完成路径", (
        limit("upload_ns", 2_500_000, floor="floor-virtio"), *zero("net_legacy_isr_reads", "blk_legacy_isr_reads")),
         setup="upload_bytes=524288", peer="upload"),
    Case("unobserved-event", "事件 · 无人观察该种类和来源", (
        limit("publish_ns", 50), *zero("allocations", "global_locks")), setup="matching_subscribers=0"),
    Case("event-wake", "事件 · 唯一命中并唤醒", (limit("wake_ns", 1_000), all_equal("awakened", 1))),
    Case("cached-object", "对象 · 已缓存版本与带期望版本的更新", (
        limit("read_ns", 500), *zero("read_device_ops", "update_payload_reads"))),
    Case("agent-call", "活动 · 程序流接口返回一个值，同核、跨核及满负载", (
        limit("local_ns", 1_000), limit("cross_ns", 5_000), limit("local_ns", 20_000, "p99"),
        limit("cross_ns", 20_000, "p99"), ratio("loaded_local_ns", "local_ns", "1.2"),
        ratio("loaded_cross_ns", "cross_ns", "1.2"), all_equal("background_agents", 10_000),
        all_equal("fanout_count", 64), *zero("wrong_results", "wrong_cpu_placements")), setup="agents=10000 fanout=64"),
    Case("step", "对象 · 一页脏数据的内存版本发布", (
        limit("small_ns", 10_000), limit("large_ns", 10_000), ratio("large_ns", "small_ns", "1.1"),
        ratio("small_ns", "large_ns", "1.1"), limit("copies_per_dirty_page", 1, "max"),
        *zero("device_ops", "stale_after_return")), setup="small_bytes=1048576 large_bytes=1073741824 dirty_bytes=4096"),
    Case("claim", "活动 · 拥挤时按 Agent 订阅图领取的耗时", (
        limit("ready100_ns", 200), limit("ready10000_ns", 200), ratio("ready10000_ns", "ready100_ns", 2)),
         setup="SCHEDULER_POLICY=dependency small_ready=100 large_ready=10000"),
    Case("context", "模型 · 第 1、100 回合组装上下文", (
        ratio("turn100_ns", "turn1_ns", 2), *zero("unchanged_sealed_reads")), setup="last_turn=100"),
    Case("edge", "程序流 · 无修改或观测点的一条边", (
        limit("edge_ns", 30), limit("edge_ns", 200, "p99"), *zero("slow_edges"))),
    Case("word-call", "程序流 · 原生 word 接口及常用内核接口覆盖", (
        limit("call_ns", 50), *zero("non_native_calls", "uncovered_word_interfaces"))),
    Case("region-fast", "环境 · 动态访问与循环不变检查外提", (
        all_equal("compares", 1), all_equal("branches", 1), all_equal("memory_ops", 1),
        *zero("other_fast_instructions", "in_loop_invariant_checks")), setup="loop_iterations=1024"),
    Case("region-atomic", "环境 · 同缓存行、分离缓存行原子加及按步提交", (
        all_equal("shared_sum", 10_000), all_equal("disjoint_sum", 10_000), all_equal("cpu_mask", 255),
        ratio("disjoint_ns", "single_ns", "1/4"), *zero("commits_at_native_stop", "wrong_versions"),
        all_equal("versions_per_dirty_step", 1), all_equal("min_lane_sum", 1250), all_equal("max_lane_sum", 1250)),
         observe=("shared_ns",),
         setup="activities=8 per_activity=1250 single_increments=10000"),
    Case("translate", "程序流 · 翻译、批量封存到可执行与回收", (
        limit("translate_seal_ns", 5_000), at_least("batch_fragments", 2), at_least("reclaimed_bytes", 1))),
    Case("getpid", "Linux · getpid 往返", (limit("getpid_ns", 250),)),
    Case("file-read", "Linux · 同一缓存只读文件的单进程和 128 进程读", (
        limit("single_ns", 2_000), ratio("parallel_ns", "single_ns", 3, "p99"), all_equal("ready_processes", 128), *zero("wrong_bytes")),
         observe=("read_tag",), setup="read_bytes=4096 processes=128"),
    Case("cow", "Linux · 独占页和共享页 COW", (
        *zero("exclusive_copies", "outside_aspace_ipis"), all_equal("shared_copies", 1), limit("shared_fault_ns", 2_000))),
    Case("fork", "Linux · 小进程 fork、exit、wait 及 stdout", (
        limit("fork_exit_wait_ns", 300_000), *zero("wrong_status", "wrong_stdout", "status_device_ops", "stdout_device_ops")),
         observe=("exit_status", "stdout_tag")),
    Case("idle-connections", "网络 · 1 条活跃连接，有无 1,024 条空闲连接", (
        ratio("with_idle_ns", "alone_ns", "1.1"),), setup="idle_peers=1024 active_peers=1", peer="echo"),
    Case("peer-replay", "网关 · 重连回放期间其他对端的投影", (
        ratio("during_replay_ns", "alone_ns", "1.1", "p99"), all_equal("replayed_outputs", 1000),
        *zero("projection_order_errors")), setup="replay_outputs=1000", peer="replay"),
    Case("harness-tool", "Harness · 含一次本地工具的回合，扣模型等待", (
        limit("net_turn_ns", 2_000_000), all_equal("tool_calls", 1), *zero("non_swap_block_ops", "flushes"),
        all_equal("publishes_per_dirty_step", 1)), observe=("gross_turn_ns", "model_wait_ns", "step_publications", "dirty_steps", "swap_block_ops"),
         setup="local_tool_calls=1", end_to_end=True, peer="tool"),
    Case("model-chunk", "模型 · 无人观察时每块的 CPU 耗时", (limit("chunk_cpu_ns", 5_000), *zero("observers")), setup="observers=0", peer="chunks"),
    Case("gateway128", "端到端 · D52 完整网关 128 会话的 net", (
        limit("net_call_ns", 20_000_000), all_equal("valid_outputs", 128), all_equal("reference_equal", 128),
        *zero("http409")), observe=("first_passed",), setup="sessions=128 seed=17", end_to_end=True, peer="fixed-model",
         host_fields=("first_passed", "reference_equal", "valid_outputs", "http409")),
    Case("measurement", "语义 · 测量开、关和拿不到时间戳时的引擎选择", (
        *zero("on_path_count_differences", "lost_stamp_path_count_differences", "sampler_locks", "sampler_allocations"),
        at_least("exercised_paths", 1), at_least("forced_lost_stamps", 1))),
    Case("organizer", "语义 · 相同内容再次组织", (all_equal("unchanged_inputs", 1), *zero("new_model_calls")), peer="organizer"),
    Case("matcher", "语义 · 匹配 prompt 的 JSON 值、稳定性、长度上限",
         (*zero("json_errors", "unstable_encodings", "over_limit"), at_least("truncated_inputs", 1)), setup="min_input_bytes=65536"),
    Case("irq-locks", "语义 · 普通线程锁内可接收中断，关中断锁已关联处理入口", (
        *zero("implicit_irq_locks", "non_interrupt_shared_irq_locks"),)),
    Case("event-queue", "语义 · 队满时合并或淘汰、同源有序及发布方流控", (
        *zero("out_of_order", "bad_merge_or_eviction", "lost_required_wakes", "over_capacity"),
        at_least("full_queue_hits", 1), at_least("flow_control_actions", 1)), setup="fill_past_capacity=1"),
    Case("append-output", "语义 · 模型输出按序可见，发布不等设备",
         zero("missing_outputs", "out_of_order", "append_device_waits"), observe=("carrier_handoffs", "append_ns"), peer="append"),
    Case("boot", "框架自检 · 现有 release boot 入口及退出时的等待计数", observe=("host_boot_ns",), end_to_end=True),
)}
