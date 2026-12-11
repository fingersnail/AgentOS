#ifndef PROBE_THREADS_H
#define PROBE_THREADS_H
#include <cpuid.h>
#include <errno.h>
#include <pthread.h>
#include <sched.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <time.h>
#include <unistd.h>
#define REQUIRE(e) do { if (!(e)) { dprintf(2, "%s failed (errno %d)\n", #e, errno); _exit(1); } } while (0)

static int requested_cpu[2];
static void affinity_unavailable(const char *call) {
    dprintf(STDOUT_FILENO, "affinity prerequisite: %s errno=%d\n", call, errno);
    _exit(77);
}
/* Plain CPU identity for the two-vCPU x86 guest if getcpu is unavailable. */
static int current_cpu(void) {
    int cpu = sched_getcpu();
    if (cpu >= 0 || errno != ENOSYS) return cpu;
    unsigned int eax, ebx, ecx, edx;
    if (!__get_cpuid(1, &eax, &ebx, &ecx, &edx)) return -1;
    return (int)(ebx >> 24);
}
static void select_cpus(void) {
    cpu_set_t available;
    CPU_ZERO(&available);
    int n = 0;
    if (sched_getaffinity(0, sizeof available, &available) != 0)
        affinity_unavailable("sched_getaffinity");
    for (int i = 0; i < CPU_SETSIZE && n < 2; i++)
        if (CPU_ISSET(i, &available)) requested_cpu[n++] = i;
    if (n != 2) { errno = EINVAL; affinity_unavailable("two eligible CPUs"); }
    if (sched_setaffinity(0, sizeof available, &available) != 0)
        affinity_unavailable("sched_setaffinity");
}

static void prefer_cpu(int lane) {
    cpu_set_t mask;
    CPU_ZERO(&mask);
    CPU_SET(requested_cpu[lane], &mask);
    if (sched_setaffinity(0, sizeof mask, &mask) != 0)
        affinity_unavailable("sched_setaffinity");
    cpu_set_t actual;
    CPU_ZERO(&actual);
    if (sched_getaffinity(0, sizeof actual, &actual) != 0)
        affinity_unavailable("sched_getaffinity");
    REQUIRE(CPU_EQUAL(&actual, &mask));
}

static uint64_t now_ns(void) {
    struct timespec ts;
    REQUIRE(clock_gettime(CLOCK_MONOTONIC, &ts) == 0);
    return (uint64_t)ts.tv_sec * 1000000000 + ts.tv_nsec;
}
#endif
