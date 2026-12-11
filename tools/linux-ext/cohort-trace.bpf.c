/* Aggregate Linux scheduling in the dedicated benchmark guest. No payloads leave the kernel. */
#include "vmlinux.h"
#include <bpf/bpf_helpers.h>
#include <bpf/bpf_core_read.h>

struct totals {
    u64 latency[32];
    u64 wake_ns, migrations, futex_wakes, empty_wakes;
};
struct {
    __uint(type, BPF_MAP_TYPE_PERCPU_ARRAY);
    __uint(max_entries, 1);
    __type(key, u32);
    __type(value, struct totals);
} counts SEC(".maps");
struct {
    __uint(type, BPF_MAP_TYPE_LRU_HASH);
    __uint(max_entries, 65536);
    __type(key, u32);
    __type(value, u64);
} waking SEC(".maps");
struct {
    __uint(type, BPF_MAP_TYPE_LRU_HASH);
    __uint(max_entries, 65536);
    __type(key, u32);
    __type(value, u8);
} futex_call SEC(".maps");

static __always_inline struct totals *local(void)
{
    u32 zero = 0;
    return bpf_map_lookup_elem(&counts, &zero);
}

static __always_inline int woke(struct bpf_raw_tracepoint_args *ctx)
{
    struct task_struct *p = (void *)ctx->args[0];
    u32 tid = BPF_CORE_READ(p, pid);
    u64 now = bpf_ktime_get_ns();
    if (tid)
        bpf_map_update_elem(&waking, &tid, &now, BPF_ANY);
    return 0;
}
SEC("raw_tp/sched_wakeup") int wake(struct bpf_raw_tracepoint_args *ctx) { return woke(ctx); }
SEC("raw_tp/sched_wakeup_new") int wake_new(struct bpf_raw_tracepoint_args *ctx) { return woke(ctx); }

SEC("raw_tp/sched_switch")
int switched(struct bpf_raw_tracepoint_args *ctx)
{
    struct task_struct *next = (void *)ctx->args[2];
    u32 tid = BPF_CORE_READ(next, pid);
    u64 *start = bpf_map_lookup_elem(&waking, &tid);
    if (!start)
        return 0;
    u64 ns = bpf_ktime_get_ns() - *start;
    bpf_map_delete_elem(&waking, &tid);
    u32 us = ns / 1000, bin = 0;
    if (us >= 1U << 16) { bin += 16; us >>= 16; }
    if (us >= 1U << 8) { bin += 8; us >>= 8; }
    if (us >= 16) { bin += 4; us >>= 4; }
    if (us >= 4) { bin += 2; us >>= 2; }
    if (us >= 2) bin++;
    struct totals *t = local();
    if (t) {
        __sync_fetch_and_add(&t->latency[bin & 31], 1);
        __sync_fetch_and_add(&t->wake_ns, ns);
    }
    return 0;
}

SEC("raw_tp/sched_migrate_task")
int migrated(void *ctx)
{
    struct totals *t = local();
    if (t) __sync_fetch_and_add(&t->migrations, 1);
    return 0;
}

SEC("tp/syscalls/sys_enter_futex")
int futex_enter(struct trace_event_raw_sys_enter *ctx)
{
    u32 op = ctx->args[1] & 0x7f;
    if (op == 1 || op == 10) { /* FUTEX_WAKE and FUTEX_WAKE_BITSET */
        u32 tid = bpf_get_current_pid_tgid();
        u8 yes = 1;
        bpf_map_update_elem(&futex_call, &tid, &yes, BPF_ANY);
    }
    return 0;
}

SEC("tp/syscalls/sys_exit_futex")
int futex_exit(struct trace_event_raw_sys_exit *ctx)
{
    u32 tid = bpf_get_current_pid_tgid();
    if (!bpf_map_lookup_elem(&futex_call, &tid))
        return 0;
    bpf_map_delete_elem(&futex_call, &tid);
    struct totals *t = local();
    if (t && ctx->ret >= 0) {
        __sync_fetch_and_add(&t->futex_wakes, 1);
        if (!ctx->ret) __sync_fetch_and_add(&t->empty_wakes, 1);
    }
    return 0;
}
char LICENSE[] SEC("license") = "GPL";
