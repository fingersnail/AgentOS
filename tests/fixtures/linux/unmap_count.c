#define _GNU_SOURCE
#include "probe_threads.h"
#include <stdatomic.h>
#include <sys/mman.h>

enum { pages = 64, stride = 4096 };
static volatile unsigned char *area;
static atomic_int phase;
static int remote_cpu;

/* Distinct translation block entries delimit just the measured syscall. */
__attribute__((noipa)) void unmap_begin(void) { __asm__ volatile ("nop" ::: "memory"); }
__attribute__((noipa)) void unmap_end(void) { __asm__ volatile ("nop; nop" ::: "memory"); }

static void *peer(void *ignored) {
    (void)ignored;
    prefer_cpu(1);
    for (size_t i = 0; i < pages; i++) REQUIRE(area[i * stride] == i);
    remote_cpu = current_cpu();
    atomic_store(&phase, 1);
    while (atomic_load(&phase) == 1) __asm__ volatile ("pause");
    return NULL;
}

int main(void) {
    select_cpus();
    prefer_cpu(0);
    area = mmap(NULL, pages * stride, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    REQUIRE(area != MAP_FAILED);
    for (size_t i = 0; i < pages; i++) area[i * stride] = i;
    pthread_t reader;
    REQUIRE(pthread_create(&reader, NULL, peer, NULL) == 0);
    while (!atomic_load(&phase)) sched_yield();
    int cpu = current_cpu();
    REQUIRE(remote_cpu >= 0 && cpu >= 0 && remote_cpu != cpu);
    unmap_begin();
    int rc = munmap((void *)area, pages * stride);
    unmap_end();
    atomic_store(&phase, 2);
    REQUIRE(rc == 0 && pthread_join(reader, NULL) == 0);
    printf("unmapped %d pages on cpu %d peer %d\n", pages, cpu, remote_cpu);
    return 0;
}
