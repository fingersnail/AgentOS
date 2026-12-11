#define _GNU_SOURCE
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>
#include <x86intrin.h>

struct sample { uint64_t ticks, cpu, status, tag, wrong_stdout; };

static uint64_t stamp(unsigned *cpu) {
    _mm_lfence();
    uint64_t t = __rdtscp(cpu);
    _mm_lfence();
    return t;
}

int main(int argc, char **argv) {
    if (argc != 3 || strlen(argv[2]) != 16) return 1;
    size_t count = strtoul(argv[1], NULL, 10);
    unsigned long long tag = strtoull(argv[2], NULL, 16);
    int exit_code = 1 + (tag & 255) % 125;
    if (!count || count > 1000000) return 2;
    struct sample *rows = calloc(count, sizeof(*rows));
    if (!rows) return 3;
    unsigned cpu;
    uint64_t overhead = UINT64_MAX;
    for (unsigned i = 0; i < 128; ++i) {
        uint64_t t = stamp(&cpu);
        uint64_t elapsed = stamp(&cpu) - t;
        if (elapsed < overhead) overhead = elapsed;
    }
    for (size_t i = 0; i < count; ++i) {
        int channel[2], status;
        if (pipe(channel)) return 4;
        uint64_t t = stamp(&cpu);
        pid_t pid = fork();
        if (pid < 0) return 5;
        if (pid == 0) {
            // Exercise inherited process stdout and give the waiting Linux parent
            // its own copy. The outer caller independently reads captured stdout.
            if (write(STDOUT_FILENO, argv[2], 16) != 16 ||
                write(channel[1], argv[2], 16) != 16) _exit(126);
            _exit(exit_code);
        }
        if (waitpid(pid, &status, 0) != pid) return 6;
        uint64_t elapsed = stamp(&cpu) - t;
        close(channel[1]);
        char received[17] = {0};
        size_t n = 0;
        while (n < 16) {
            ssize_t got = read(channel[0], received + n, 16 - n);
            if (got < 0) return 7;
            if (got == 0) break;
            n += got;
        }
        close(channel[0]);
        rows[i] = (struct sample){
            elapsed > overhead ? elapsed - overhead : 0, cpu,
            WIFEXITED(status) ? (uint64_t)WEXITSTATUS(status) : UINT64_MAX,
            strtoull(received, NULL, 16), n != 16 || memcmp(argv[2], received, 16) != 0,
        };
    }
    return fwrite(rows, sizeof(*rows), count, stdout) == count && !fflush(stdout) ? 0 : 8;
}
