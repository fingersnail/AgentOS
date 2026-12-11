/* Only SCHED_EXT tasks enter these callbacks (SCX_OPS_SWITCH_PARTIAL).
 * Linux owns blocking and waking; this code only orders runnable work. */
#include "vmlinux.h"
#include <bpf/bpf_helpers.h>
#include <bpf/bpf_tracing.h>

extern s32 scx_bpf_create_dsq(u64 id, s32 node) __ksym;
extern s32 scx_bpf_select_cpu_dfl(struct task_struct *p, s32 prev, u64 flags, bool *idle) __ksym;
extern bool scx_bpf_test_and_clear_cpu_idle(s32 cpu) __ksym;
extern bool bpf_cpumask_test_cpu(u32 cpu, const struct cpumask *mask) __ksym;
extern void scx_bpf_dsq_insert(struct task_struct *p, u64 id, u64 slice, u64 flags) __ksym;
extern void scx_bpf_dsq_insert_vtime(struct task_struct *p, u64 id, u64 slice, u64 vtime, u64 flags) __ksym;
extern s32 scx_bpf_dsq_nr_queued(u64 id) __ksym;
extern bool scx_bpf_dsq_move_to_local(u64 id) __ksym;
extern u32 scx_bpf_nr_cpu_ids(void) __ksym;
extern s32 scx_bpf_task_cpu(const struct task_struct *p) __ksym;

enum { FIRST_QUEUE = 17, MAX_QUEUES = 256, SLICE_NS = 4000000 };
static u32 nr_queues;
/* Clocks and steal cursors on independent CPUs should not share a cache line. */
static struct { u64 vtime; u32 cursor; } __attribute__((aligned(64))) queues[MAX_QUEUES];
static __always_inline u32 home(s32 cpu) { return (u32)cpu & (MAX_QUEUES - 1); }
struct edge { u32 waiter, provider; };
struct hint { u32 waiting; s32 cpu; };
#define HASH_MAP(name, key_t, value_t) \
    struct { __uint(type, BPF_MAP_TYPE_HASH); __uint(max_entries, 65536); \
             __type(key, key_t); __type(value, value_t); \
             __uint(pinning, LIBBPF_PIN_BY_NAME); } name SEC(".maps")

HASH_MAP(m7_wait_edges, struct edge, u32);
HASH_MAP(m7_wait_hint, u32, struct hint);
HASH_MAP(m7_wait_tasks, u32, u32);

enum { ENQUEUE, BOOST, NEAR, DISPATCH, LOCAL, CONTESTED, STEAL, COUNTERS };
struct {
    __uint(type, BPF_MAP_TYPE_PERCPU_ARRAY);
    __uint(max_entries, COUNTERS);
    __type(key, u32);
    __type(value, u64);
    __uint(pinning, LIBBPF_PIN_BY_NAME);
} m7_wait_counts SEC(".maps");

static __always_inline u64 count(u32 index)
{
    u64 *value = bpf_map_lookup_elem(&m7_wait_counts, &index);
    return value ? __sync_fetch_and_add(value, 1) : 0;
}

SEC("struct_ops/select_cpu")
s32 BPF_PROG(wait_select, struct task_struct *p, s32 prev, u64 flags)
{
    if (flags & SCX_WAKE_SYNC) {
        /* Hand off an observed one-to-one reply on the sender's core. Multiple
         * waiters, affinity changes and competing queued work use normal placement. */
        struct edge reply = { .waiter = p->tgid, .provider = bpf_get_current_pid_tgid() >> 32 };
        if (bpf_map_lookup_elem(&m7_wait_edges, &reply)) {
            struct hint *source = bpf_map_lookup_elem(&m7_wait_hint, &reply.provider);
            s32 here = bpf_get_smp_processor_id();
            if (source && source->waiting == 1 && prev == here &&
                bpf_cpumask_test_cpu(here, p->cpus_ptr) &&
                !scx_bpf_dsq_nr_queued(FIRST_QUEUE + home(here))) {
                p->scx.dsq_vtime = queues[home(here)].vtime;
                scx_bpf_dsq_insert(p, SCX_DSQ_LOCAL, SLICE_NS, 0);
                count(NEAR);
                return here;
            }
        }
    }
    if (prev >= 0 && bpf_cpumask_test_cpu(prev, p->cpus_ptr) && scx_bpf_test_and_clear_cpu_idle(prev)) {
        p->scx.dsq_vtime = queues[home(prev)].vtime;
        scx_bpf_dsq_insert(p, SCX_DSQ_LOCAL, SLICE_NS, 0);
        count(LOCAL);
        return prev;
    }
    bool idle = 0;
    s32 cpu = scx_bpf_select_cpu_dfl(p, prev, flags, &idle);
    if (idle) {
        p->scx.dsq_vtime = queues[home(cpu)].vtime;
        scx_bpf_dsq_insert(p, SCX_DSQ_LOCAL, SLICE_NS, 0);
        count(LOCAL);
    }
    return cpu;
}

SEC("struct_ops/enqueue")
void BPF_PROG(wait_enqueue, struct task_struct *p, u64 flags)
{
    u32 id = p->tgid;
    u32 q = home(scx_bpf_task_cpu(p));
    u64 now = queues[q].vtime, floor = now - SLICE_NS, vtime = p->scx.dsq_vtime;
    /* Translate remote clocks on migration and bound the credit from sleeping.
     * A partial slice of wake credit cannot give a whole provider tree priority
     * for every slice throughout a long wait4. */
    if ((s64)(vtime - now) > SLICE_NS)
        vtime = now + SLICE_NS;
    if (flags & SCX_ENQ_WAKEUP) {
        struct hint *hint = bpf_map_lookup_elem(&m7_wait_hint, &id);
        if (hint && hint->waiting) {
            vtime -= SLICE_NS / 2;
            count(BOOST);
        }
    }
    if ((s64)(vtime - floor) < 0)
        vtime = floor;
    count(ENQUEUE);
    scx_bpf_dsq_insert_vtime(p, FIRST_QUEUE + q, SLICE_NS, vtime, flags);
}

SEC("struct_ops/dispatch")
void BPF_PROG(wait_dispatch, s32 cpu, struct task_struct *prev)
{
    u32 q = home(cpu), n = nr_queues;
    count(DISPATCH);
    if (scx_bpf_dsq_move_to_local(FIRST_QUEUE + q) || n <= 1)
        return;
    /* Prefer surplus work so the donor keeps its next runnable task. If the
     * only choice is a lone waiter on a busy peer, use this dispatch to run it.
     * A broadcast waiter may hold up the other recipients until it gets CPU. */
    u32 donor = queues[q].cursor, lone = MAX_QUEUES;
    for (u32 i = 0; i < 8 && i < n; i++) {
        if (++donor >= n)
            donor = 0;
        if (donor == q)
            continue;
        s32 waiting = scx_bpf_dsq_nr_queued(FIRST_QUEUE + donor);
        if (waiting > 1 && scx_bpf_dsq_move_to_local(FIRST_QUEUE + donor)) {
            count(STEAL);
            queues[q].cursor = donor;
            return;
        }
        if (waiting == 1 && lone == MAX_QUEUES)
            lone = donor;
    }
    if (lone < MAX_QUEUES && scx_bpf_dsq_move_to_local(FIRST_QUEUE + lone)) {
        donor = lone;
        count(STEAL);
    }
    queues[q].cursor = donor;
}

SEC("struct_ops/enable")
void BPF_PROG(wait_enable, struct task_struct *p)
{
    u32 tid = p->pid, tgid = p->tgid;
    bpf_map_update_elem(&m7_wait_tasks, &tid, &tgid, BPF_ANY);
    p->scx.dsq_vtime = queues[home(scx_bpf_task_cpu(p))].vtime;
}

SEC("struct_ops/disable")
void BPF_PROG(wait_disable, struct task_struct *p)
{
    u32 tid = p->pid;
    bpf_map_delete_elem(&m7_wait_tasks, &tid);
}

SEC("struct_ops/running")
void BPF_PROG(wait_running, struct task_struct *p)
{
    u32 q = home(bpf_get_smp_processor_id());
    u64 now = queues[q].vtime, task = p->scx.dsq_vtime;
    if ((s64)(task - now) > 0)
        __sync_val_compare_and_swap(&queues[q].vtime, now, task);
}

SEC("struct_ops/stopping")
void BPF_PROG(wait_stopping, struct task_struct *p, bool runnable)
{
    u64 left = p->scx.slice;
    u32 weight = p->scx.weight;
    if (left < SLICE_NS && weight)
        p->scx.dsq_vtime += (SLICE_NS - left) * 100 / weight;
}

SEC("struct_ops.s/init")
s32 BPF_PROG(wait_init)
{
    u32 possible = scx_bpf_nr_cpu_ids();
    nr_queues = possible < MAX_QUEUES ? possible : MAX_QUEUES;
    for (u32 q = 0; q < MAX_QUEUES && q < possible; q++) {
        s32 rc = scx_bpf_create_dsq(FIRST_QUEUE + q, -1);
        if (rc)
            return rc;
    }
    return 0;
}

SEC(".struct_ops.link")
struct sched_ext_ops m7_wait = {
    .select_cpu = (void *)wait_select,
    .enqueue = (void *)wait_enqueue,
    .dispatch = (void *)wait_dispatch,
    .enable = (void *)wait_enable,
    .disable = (void *)wait_disable,
    .running = (void *)wait_running,
    .stopping = (void *)wait_stopping,
    .init = (void *)wait_init,
    .flags = SCX_OPS_SWITCH_PARTIAL,
    .timeout_ms = 5000,
    .name = "m7_wait",
};
char LICENSE[] SEC("license") = "GPL";
