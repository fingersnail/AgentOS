#define _GNU_SOURCE
#include "probe_threads.h"
#include <fcntl.h>
#include <signal.h>
#include <stdatomic.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/wait.h>

enum { PAGE = 4096 };
static volatile unsigned char *area;
static const char *mode;
static size_t npages;
static atomic_int phase;
static int reader_cpu, writer_cpu;
static int witness = -1;
static void until(int value) { while (atomic_load(&phase) < value) sched_yield(); }
static unsigned char pattern(size_t i) { return (unsigned char)(31 + i * 37 + (i >> 8)); }

static int wait_for_cpu(int peer, int same) {
    uint64_t deadline = now_ns() + 1000000000ULL;
    do {
        int cpu = current_cpu();
        if (cpu >= 0 && (cpu == peer) == same) return cpu;
        sched_yield();
    } while (now_ns() < deadline);
    printf("reading %s cpu placement unavailable peer=%d require_same=%d\n", mode, peer, same);
    return -1;
}

static void *reader(void *unused) {
    (void)unused;
    prefer_cpu(1);
    reader_cpu = current_cpu();
    REQUIRE(reader_cpu >= 0);
    for (size_t i = 0; i < npages; i++) REQUIRE(area[i * PAGE] == 17);
    REQUIRE(current_cpu() == reader_cpu);
    atomic_store(&phase, 1);
    until(2);
    int cpu = wait_for_cpu(reader_cpu, 1);
    REQUIRE(cpu >= 0 && cpu != writer_cpu);
    if (witness >= 0) {
        REQUIRE(write(witness, "R", 1) == 1);
        if (!strcmp(mode, "smp-unmap")) (void)area[0];
        else area[0] = 93;
    }
    else {
        for (size_t i = 0; i < npages * PAGE; i++) REQUIRE(area[i] == pattern(i));
        printf("reading %s writer_cpu=%d reader_cpu=%d bytes=%zu\n", mode, writer_cpu, cpu, npages * PAGE);
    }
    return NULL;
}

static void trial(void) {
    prefer_cpu(0);
    int region = !strcmp(mode, "smp-region");
    const char *path = getenv("PROBE_REGION");
    int fd = region ? open(path ? path : "/data/region.bin", O_RDWR) : -1;
    REQUIRE(!region || fd >= 0);
    size_t len = npages * PAGE;
    int flags = region ? MAP_SHARED : MAP_PRIVATE | MAP_ANONYMOUS;
    area = mmap(NULL, len, PROT_READ | PROT_WRITE, flags, fd, 0);
    REQUIRE((void *)area != MAP_FAILED);
    for (size_t i = 0; i < npages; i++) area[i * PAGE] = 17;
    atomic_store(&phase, 0);
    pthread_t thread;
    REQUIRE(pthread_create(&thread, NULL, reader, NULL) == 0);
    until(1);
    writer_cpu = wait_for_cpu(reader_cpu, 0);
    REQUIRE(writer_cpu >= 0);
    int protect = !strcmp(mode, "smp-protect");
    if (protect) REQUIRE(mprotect((void *)area, len, PROT_READ) == 0);
    else if (!region) {
        uint64_t start = now_ns();
        REQUIRE(munmap((void *)area, len) == 0);
        printf("reading munmap pages=%zu ns=%llu\n", npages, (unsigned long long)(now_ns() - start));
        if (!strcmp(mode, "smp-remap")) {
            void *replacement = mmap((void *)area, len, PROT_READ | PROT_WRITE, flags | MAP_FIXED, -1, 0);
            REQUIRE(replacement == area);
        }
    }
    if (region || !strcmp(mode, "smp-remap")) {
        for (size_t i = 0; i < len; i++) area[i] = pattern(i);
        for (size_t i = 0; i < len; i++) REQUIRE(area[i] == pattern(i));
    }
    atomic_store(&phase, 2);
    REQUIRE(pthread_join(thread, NULL) == 0);
    REQUIRE(!protect && strcmp(mode, "smp-unmap"));
    REQUIRE(munmap((void *)area, len) == 0);
    if (region) close(fd);
}

int main(int argc, char **argv) {
    setvbuf(stdout, NULL, _IONBF, 0);
    REQUIRE(argc == 2);
    mode = argv[1];
    select_cpus();
    npages = 1;
    if (!strcmp(mode, "smp-unmap") || !strcmp(mode, "smp-protect")) {
        int ack[2];
        REQUIRE(pipe(ack) == 0);
        pid_t child = fork();
        REQUIRE(child >= 0);
        if (!child) { close(ack[0]); witness = ack[1]; trial(); _exit(1); }
        close(ack[1]);
        char mark = 0;
        REQUIRE(read(ack[0], &mark, 1) == 1 && mark == 'R');
        int status;
        REQUIRE(waitpid(child, &status, 0) == child);
        printf("reading %s wait_status=%d expected_signal=%d\n", mode, status, SIGSEGV);
        REQUIRE(WIFSIGNALED(status) && WTERMSIG(status) == SIGSEGV);
    } else if (!strcmp(mode, "smp-remap")) {
        for (npages = 1; npages <= 64; npages *= 8) trial();
    } else if (!strcmp(mode, "smp-region")) trial();
    else return 2;
    printf("ok %s\n", mode);
    return 0;
}
