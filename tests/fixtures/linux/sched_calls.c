#define _GNU_SOURCE
#include "probe_threads.h"
#include <linux/futex.h>
#include <stdatomic.h>
#include <string.h>
#include <sys/syscall.h>

enum { N = 16 };
static _Atomic int word, done, waiting;
static _Atomic unsigned long progress;
static uint64_t begin[N], entered[N];
static int busy_cpu, worker_cpu, sender_cpu, process_id;
static pthread_barrier_t barrier;

static long futex(_Atomic int *addr, int op, int value) {
    return syscall(SYS_futex, addr, op, value, NULL, NULL, 0);
}
static void *compute(void *unused) {
    (void)unused;
    prefer_cpu(1);
    busy_cpu = current_cpu();
    unsigned long x = 1;
    while (!atomic_load(&done)) {
        for (int j = 0; j < 2048; j++) x = x * 3 + 1;
        atomic_store(&progress, x | 1);
        atomic_fetch_add(&progress, 2);
    }
    return NULL;
}
static void *resume_work(void *unused) {
    (void)unused;
    prefer_cpu(1);
    for (int i = 0; i < N; i++) {
        atomic_store(&waiting, i + 1);
        REQUIRE(futex(&word, FUTEX_WAIT_PRIVATE, 0) == 0);
        entered[i] = now_ns();
        worker_cpu = current_cpu();
        REQUIRE(worker_cpu >= 0 && worker_cpu == busy_cpu && worker_cpu != sender_cpu);
    }
    return NULL;
}
static void dispatch(void) {
    pthread_t busy, worker;
    prefer_cpu(0);
    sender_cpu = current_cpu();
    REQUIRE(pthread_create(&busy, NULL, compute, NULL) == 0);
    REQUIRE(pthread_create(&worker, NULL, resume_work, NULL) == 0);
    for (int i = 0; i < N; i++) {
        while (atomic_load(&waiting) != i + 1) sched_yield();
        unsigned long observed = atomic_load(&progress);
        while (atomic_load(&progress) == observed) sched_yield();
        long woke;
        do {
            begin[i] = now_ns();
            woke = futex(&word, FUTEX_WAKE_PRIVATE, 1);
            REQUIRE(woke == 0 || woke == 1);
        } while (!woke);
    }
    REQUIRE(pthread_join(worker, NULL) == 0);
    atomic_store(&done, 1);
    REQUIRE(pthread_join(busy, NULL) == 0);
    REQUIRE(sender_cpu >= 0 && busy_cpu == worker_cpu && worker_cpu != sender_cpu);
    uint64_t sorted[N];
    for (int i = 0; i < N; i++) {
        REQUIRE(entered[i] >= begin[i]);
        printf("reading dispatch_window target=%d begin=%lu end=%lu\n", worker_cpu, begin[i], entered[i]);
        uint64_t value = entered[i] - begin[i];
        int j = i;
        while (j && sorted[j-1] > value) { sorted[j] = sorted[j-1]; j--; }
        sorted[j] = value;
    }
    printf("reading cpu=%d target=%d samples=%d wake_to_run_p50_ns=%lu p99_ns=%lu\n",
           sender_cpu, worker_cpu, N, sorted[(N-1)/2], sorted[N-1]);
}
struct lane { int index, cpu; uint64_t elapsed[8][3]; };
static void *calls(void *arg) {
    struct lane *lane = arg;
    prefer_cpu(lane->index);
    lane->cpu = current_cpu();
    pthread_barrier_wait(&barrier);
    uint64_t previous = 0;
    for (int i = 0; i < 8; i++) {
        struct timespec ts;
        uint64_t a = now_ns();
        REQUIRE(syscall(SYS_getpid) == process_id);
        uint64_t b = now_ns();
        REQUIRE(syscall(SYS_clock_gettime, CLOCK_MONOTONIC, &ts) == 0);
        uint64_t c = now_ns();
        REQUIRE(futex(&word, FUTEX_WAIT_PRIVATE, 1) == -1 && errno == EAGAIN);
        uint64_t d = now_ns();
        uint64_t time = (uint64_t)ts.tv_sec * 1000000000 + ts.tv_nsec;
        REQUIRE(a <= b && b <= time && time <= c && c <= d && previous <= time);
        previous = time;
        lane->elapsed[i][0] = b-a; lane->elapsed[i][1] = c-b; lane->elapsed[i][2] = d-c;
    }
    return NULL;
}
static void syscalls(void) {
    struct lane lanes[2] = {{.index=0}, {.index=1}};
    pthread_t child;
    process_id = getpid();
    REQUIRE(pthread_barrier_init(&barrier, NULL, 2) == 0);
    REQUIRE(pthread_create(&child, NULL, calls, &lanes[1]) == 0);
    calls(&lanes[0]);
    REQUIRE(pthread_join(child, NULL) == 0);
    REQUIRE(lanes[0].cpu >= 0 && lanes[1].cpu >= 0 && lanes[0].cpu != lanes[1].cpu);
    for (int j=0; j<2; j++) for (int i=0; i<8; i++) {
        uint64_t *v = lanes[j].elapsed[i];
        printf("reading cpu=%d round=%d getpid_ns=%lu clock_ns=%lu futex_ns=%lu\n",
               lanes[j].cpu, i, v[0], v[1], v[2]);
    }
}
int main(int argc, char **argv) {
    REQUIRE(argc == 2);
    select_cpus();
    if (!strcmp(argv[1], "busy-dispatch")) dispatch();
    else if (!strcmp(argv[1], "syscalls")) syscalls();
    else return 2;
    printf("ok %s\n", argv[1]);
    return 0;
}
