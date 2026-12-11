#define _GNU_SOURCE
#include "probe_threads.h"
#include <stdatomic.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/wait.h>

enum { PAGE = 4096, LANES = 4 };
static volatile unsigned char *mapping;
static atomic_int arrived;
static int lanes[LANES];

static void first_gib(void) {
    enum { CHUNKS = 64, LENGTH = 16 << 20 };
    volatile unsigned char *regions[CHUNKS];
    for (int i = 0; i < CHUNKS; i++) {
        regions[i] = mmap(NULL, LENGTH, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (regions[i] == MAP_FAILED) {
            dprintf(1, "d52 prerequisite: 1 GiB anonymous allocation, chunk=%d errno=%d\n", i, errno);
            _exit(77);
        }
    }
    struct rusage before = {0}, after = {0};
    int counted = getrusage(RUSAGE_SELF, &before) == 0;
    uint64_t start = now_ns();
    for (int i = 0; i < CHUNKS; i++)
        for (size_t offset = 0; offset < LENGTH; offset += PAGE) regions[i][offset] = i + 1;
    uint64_t elapsed = now_ns() - start;
    counted = counted && getrusage(RUSAGE_SELF, &after) == 0;
    for (int i = 0; i < CHUNKS; i++)
        for (size_t offset = 0; offset < LENGTH; offset += PAGE) REQUIRE(regions[i][offset] == i + 1);
    printf("reading first_write_ns %llu\n", (unsigned long long)elapsed);
    long faults = after.ru_minflt - before.ru_minflt;
    if (counted && faults > 0) printf("reading first_write_faults %ld\n", faults);
    for (int i = 0; i < CHUNKS; i++) REQUIRE(munmap((void *)regions[i], LENGTH) == 0);
}

static void *faults(void *arg) {
    int lane = (int)(intptr_t)arg;
    cpu_set_t mask;
    CPU_ZERO(&mask);
    CPU_SET(lanes[lane], &mask);
    if (sched_setaffinity(0, sizeof mask, &mask)) affinity_unavailable("sched_setaffinity");
    REQUIRE(current_cpu() == lanes[lane]);
    atomic_fetch_add(&arrived, 1);
    while (atomic_load(&arrived) < LANES) sched_yield();
    // Separate bytes allow all four first stores to race on a new page without a C data race.
    for (int group = 0; group < 64; group++) {
        size_t first = group * (1 + LANES) * PAGE;
        mapping[first + lane] = 41 + lane;
        mapping[first + (1 + lane) * PAGE] = 81 + lane;
    }
    REQUIRE(current_cpu() == lanes[lane]);
    return NULL;
}

static void affinity_mask(void) {
    cpu_set_t original;
    if (sched_getaffinity(0, sizeof original, &original)) affinity_unavailable("sched_getaffinity");
    for (int round = 0; round < 32; round++) {
        cpu_set_t mask, actual;
        CPU_ZERO(&mask);
        for (int cpu = 0; cpu < CPU_SETSIZE; cpu++)
            if (CPU_ISSET(cpu, &original) && (cpu & 1) == (round & 1)) CPU_SET(cpu, &mask);
        if (CPU_COUNT(&mask) < 2) affinity_unavailable("two eligible CPUs per mask");
        if (sched_setaffinity(0, sizeof mask, &mask)) affinity_unavailable("sched_setaffinity");
        REQUIRE(sched_getaffinity(0, sizeof actual, &actual) == 0 && CPU_EQUAL(&mask, &actual));
        for (int i = 0; i < 8; i++) {
            sched_yield();
            int cpu = current_cpu();
            REQUIRE(cpu >= 0 && CPU_ISSET(cpu, &mask));
        }
    }
}

static void fault_race(void) {
    cpu_set_t available;
    if (sched_getaffinity(0, sizeof available, &available)) affinity_unavailable("sched_getaffinity");
    int n = 0;
    for (int cpu = 0; cpu < CPU_SETSIZE && n < LANES; cpu++)
        if (CPU_ISSET(cpu, &available)) lanes[n++] = cpu;
    if (n != LANES) affinity_unavailable("four eligible CPUs");
    size_t length = 64 * (1 + LANES) * PAGE;
    mapping = mmap(NULL, length, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    REQUIRE(mapping != MAP_FAILED);
    pthread_t workers[LANES];
    for (int i = 0; i < LANES; i++) REQUIRE(!pthread_create(&workers[i], NULL, faults, (void *)(intptr_t)i));
    for (int i = 0; i < LANES; i++) REQUIRE(!pthread_join(workers[i], NULL));
    for (int g = 0; g < 64; g++) {
        for (int i = 0; i < LANES; i++) {
            size_t first = g * (1 + LANES) * PAGE;
            REQUIRE(mapping[first + i] == 41 + i && mapping[first + (1 + i) * PAGE] == 81 + i);
        }
    }
    REQUIRE(!munmap((void *)mapping, length));
}

static void pcid(void) {
    select_cpus();
    prefer_cpu(0);
    // fork gives the two processes equal VAs in distinct address spaces.
    mapping = mmap(NULL, PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    REQUIRE(mapping != MAP_FAILED);
    mapping[0] = 17;
    int to_child[2], to_parent[2];
    REQUIRE(!pipe(to_child) && !pipe(to_parent));
    pid_t child = fork();
    REQUIRE(child >= 0);
    char token = 1;
    for (int turn = 0; turn < 64; turn++) {
        if (!child) {
            REQUIRE(read(to_child[0], &token, 1) == 1);
            REQUIRE(mapping[0] == (turn ? 128 + turn - 1 : 17));
            mapping[0] = 128 + turn;
            REQUIRE(current_cpu() == requested_cpu[0]);
            REQUIRE(write(to_parent[1], &token, 1) == 1);
        } else {
            REQUIRE(mapping[0] == (turn ? turn - 1 : 17));
            mapping[0] = turn;
            REQUIRE(write(to_child[1], &token, 1) == 1);
            REQUIRE(read(to_parent[0], &token, 1) == 1);
            REQUIRE(current_cpu() == requested_cpu[0] && mapping[0] == turn);
        }
    }
    if (!child) _exit(0);
    int status;
    REQUIRE(waitpid(child, &status, 0) == child && status == 0);
}

int main(int argc, char **argv) {
    REQUIRE(argc == 2);
    if (!strcmp(argv[1], "first-gib")) first_gib();
    else if (!strcmp(argv[1], "affinity-mask")) affinity_mask();
    else if (!strcmp(argv[1], "fault-race")) fault_race();
    else if (!strcmp(argv[1], "pcid")) pcid();
    else return 2;
    printf("ok %s\n", argv[1]);
    return 0;
}
