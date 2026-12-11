#define _GNU_SOURCE
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/syscall.h>
#include <unistd.h>
#include <x86intrin.h>

struct sample { uint64_t ticks, cpu; };

static uint64_t stamp(unsigned *cpu) {
    _mm_lfence();
    uint64_t t = __rdtscp(cpu);
    _mm_lfence();
    return t;
}

int main(int argc, char **argv) {
    if (argc != 2) return 1;
    size_t count = strtoul(argv[1], NULL, 10);
    if (!count || count > 1000000) return 2;
    struct sample *rows = calloc(count, sizeof(*rows));
    if (!rows) return 3;
    unsigned cpu;
    uint64_t overhead = UINT64_MAX;
    for (unsigned i = 0; i < 128; i++) {
        uint64_t t = stamp(&cpu);
        uint64_t elapsed = stamp(&cpu) - t;
        if (elapsed < overhead) overhead = elapsed;
    }
    long expected = syscall(SYS_getpid);
    if (expected <= 0) return 4;
    for (size_t i = 0; i < count; i++) {
        uint64_t t = stamp(&cpu);
        long result = syscall(SYS_getpid);
        uint64_t elapsed = stamp(&cpu) - t;
        if (result != expected) return 5;
        rows[i] = (struct sample){elapsed > overhead ? elapsed - overhead : 0, cpu};
    }
    return fwrite(rows, sizeof(*rows), count, stdout) == count && !fflush(stdout) ? 0 : 6;
}
