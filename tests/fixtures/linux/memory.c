#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

enum { MAX_LENGTH = 2 * 1024 * 1024, GUARD = 4096 };
static _Alignas(4096) uint8_t src[MAX_LENGTH + 2 * GUARD + 64];
static _Alignas(4096) uint8_t dst[MAX_LENGTH + 2 * GUARD + 64];
static const size_t lengths[] = {0, 1, 63, 64, 4095, 4096, 65537, MAX_LENGTH};
static const size_t offsets[][2] = {{0, 0}, {1, 7}, {63, 1}, {7, 63}};

static uint8_t pattern(size_t i) {
    return (uint8_t)(37 * i + (i >> 8) + (i >> 16));
}

static void check(const char *operation, size_t len, size_t from, size_t to, int copied) {
    const size_t start = GUARD + to;
    for (size_t i = 0; i < len + 2 * GUARD + 64; i++) {
        uint8_t expected = 0x76;
        if (i >= start && i - start < len)
            expected = copied ? pattern(GUARD + from + i - start) : 0xc5;
        if (dst[i] != expected) {
            fprintf(stderr, "%s len=%zu offsets=%zu/%zu byte=%zu expected=%u actual=%u\n",
                    operation, len, from, to, i, (unsigned)expected, (unsigned)dst[i]);
            exit(1);
        }
    }
}

static void pipe_copy(const int fds[2], size_t len, size_t from, size_t to) {
    size_t pos = 0;
    while (pos < len) {
        const size_t chunk = len - pos < 2048 ? len - pos : 2048;
        ssize_t sent;
        do {
            sent = write(fds[1], src + GUARD + from + pos, chunk);
        } while (sent < 0 && errno == EINTR);
        if (sent <= 0) { perror("write pipe"); exit(1); }
        size_t received = 0;
        while (received < (size_t)sent) {
            ssize_t n = read(fds[0], dst + GUARD + to + pos + received, (size_t)sent - received);
            if (n < 0 && errno == EINTR) continue;
            if (n <= 0) { perror("read pipe"); exit(1); }
            received += (size_t)n;
        }
        pos += (size_t)sent;
    }
}

int main(void) {
    int fds[2];
    if (pipe(fds) != 0) { perror("pipe"); return 1; }
    for (size_t i = 0; i < sizeof(src); i++) src[i] = pattern(i);
    for (size_t n = 0; n < sizeof(lengths) / sizeof(lengths[0]); n++) {
        size_t len = lengths[n];
        for (size_t k = 0; k < sizeof(offsets) / sizeof(offsets[0]); k++) {
            size_t from = offsets[k][0], to = offsets[k][1];
            memset(dst, 0x76, len + 2 * GUARD + 64);
            memset(dst + GUARD + to, 0xc5, len);
            check("fill", len, from, to, 0);
            memcpy(dst + GUARD + to, src + GUARD + from, len);
            check("copy", len, from, to, 1);
            memset(dst + GUARD + to, 0x19, len);
            pipe_copy(fds, len, from, to);
            check("pipe", len, from, to, 1);
        }
        printf("memory-linux %zu 4\n", len);
    }
    close(fds[0]);
    close(fds[1]);
    return 0;
}
