#define _GNU_SOURCE
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>
#include <x86intrin.h>

enum { readers = 128, page = 4096 };
struct sample { uint64_t ticks, cpu, wrong; };
static unsigned char expected[page];

static uint64_t stamp(unsigned *cpu) {
    _mm_lfence();
    uint64_t t = __rdtscp(cpu);
    _mm_lfence();
    return t;
}

static void receive(int fd, void *out, size_t count) {
    char *p = out;
    while (count) {
        ssize_t n = read(fd, p, count);
        if (n <= 0) _exit(10);
        p += n;
        count -= n;
    }
}

static struct sample measure(int fd, unsigned char *buf, uint64_t overhead) {
    unsigned cpu;
    uint64_t t = stamp(&cpu);
    ssize_t n = pread(fd, buf, page, 0);
    uint64_t ticks = stamp(&cpu) - t;
    return (struct sample){ticks > overhead ? ticks - overhead : 0, cpu,
                           n != page || memcmp(buf, expected, page) != 0};
}

int main(int argc, char **argv) {
    if (argc != 2) return 1;
    unsigned long count = strtoul(argv[1], NULL, 10);
    if (!count || count > 200000) return 2;
    struct sample *single = calloc(count, sizeof(*single));
    struct sample *parallel = calloc(count, sizeof(*parallel));
    int fd = open("/m8-ro.bin", O_RDONLY);
    unsigned char buf[page] = {0};
    if (!single || !parallel || fd < 0 || pread(fd, expected, page, 0) != page) return 3;
    unsigned cpu;
    uint64_t overhead = UINT64_MAX;
    for (unsigned i = 0; i < 128; ++i) {
        uint64_t t = stamp(&cpu);
        uint64_t elapsed = stamp(&cpu) - t;
        if (elapsed < overhead) overhead = elapsed;
    }
    for (unsigned long i = 0; i < count; ++i) single[i] = measure(fd, buf, overhead);
    close(fd);

    int ready[2], start[2], results[2];
    if (pipe(ready) || pipe(start) || pipe(results)) return 4;
    for (unsigned i = 0; i < readers; ++i) {
        pid_t pid = fork();
        if (pid < 0) return 5;
        if (pid == 0) {
            close(results[0]);
            close(start[1]);
            close(ready[0]);
            int opened = open("/m8-ro.bin", O_RDONLY);
            char ok = opened >= 0 && pread(opened, buf, page, 0) == page;
            if (write(ready[1], &ok, 1) != 1) _exit(6);
            close(ready[1]);
            receive(start[0], &ok, 1);
            for (unsigned long j = i; j < count; j += readers) {
                parallel[j / readers] = measure(opened, buf, overhead);
            }
            // Send results after this reader's timed loop. Keep each write atomic
            // so that interleaving different readers never splits a sample.
            size_t rows = (count + readers - 1 - i) / readers;
            for (size_t pos = 0; pos < rows;) {
                size_t n = rows - pos < 128 ? rows - pos : 128;
                size_t bytes = n * sizeof(*parallel);
                if (write(results[1], parallel + pos, bytes) != (ssize_t)bytes) _exit(7);
                pos += n;
            }
            _exit(0);
        }
    }
    close(ready[1]);
    close(start[0]);
    close(results[1]);
    char tokens[readers];
    receive(ready[0], tokens, readers);
    uint64_t ready_count = 0;
    for (size_t i = 0; i < readers; ++i) ready_count += tokens[i] == 1;
    if (write(start[1], tokens, readers) != readers) return 8;
    receive(results[0], parallel, count * sizeof(*parallel));
    for (unsigned i = 0; i < readers; ++i) {
        int status;
        if (wait(&status) < 0 || !WIFEXITED(status) || WEXITSTATUS(status)) return 9;
    }
    return fwrite(expected, 1, page, stdout) != page ||
           fwrite(&ready_count, sizeof(ready_count), 1, stdout) != 1 ||
           fwrite(single, sizeof(*single), count, stdout) != count ||
           fwrite(parallel, sizeof(*parallel), count, stdout) != count || fflush(stdout);
}
