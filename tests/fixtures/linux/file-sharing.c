#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/futex.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#define CHECK(expr) do { if (!(expr)) { dprintf(2, "file sharing line %d errno %d\n", __LINE__, errno); _exit(1); } } while (0)

int main(void) {
    char path[] = "/tmp/shared-file-XXXXXX", alias[64], notice;
    int fd = mkstemp(path), ready[2], done[2];
    CHECK(fd >= 0 && snprintf(alias, sizeof(alias), "%s-link", path) > 0);
    CHECK(link(path, alias) == 0 && ftruncate(fd, 4096) == 0);
    int reader = open(alias, O_RDONLY);
    CHECK(reader >= 0 && pipe(ready) == 0 && pipe(done) == 0);
    _Atomic int *parent = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    unsigned char *private = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
    CHECK(parent != MAP_FAILED && private != MAP_FAILED);
    private[0] = 99;
    atomic_store(&parent[0], 17);
    pid_t pid = fork();
    CHECK(pid >= 0);
    if (!pid) {
        int other = open(alias, O_RDWR);
        CHECK(other >= 0);
        _Atomic int *child = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, other, 0);
        CHECK(child != MAP_FAILED && child != parent);
        CHECK(atomic_load(&child[0]) == 17 && private[0] == 99);
        CHECK(write(ready[1], "R", 1) == 1);
        atomic_store(&child[1], 43);
        CHECK(syscall(SYS_futex, &child[1], FUTEX_WAKE, 1, NULL, NULL, 0) >= 0);
        CHECK(read(done[0], &notice, 1) == 1);
        int value = 0;
        CHECK(pread(other, &value, sizeof(value), 8) == sizeof(value) && value == 71);
        atomic_store(&child[3], 87);
        CHECK(write(ready[1], "C", 1) == 1);
        for (;;) pause();
    }
    CHECK(read(ready[0], &notice, 1) == 1 && notice == 'R');
    struct timespec timeout = {.tv_sec = 3};
    long result = syscall(SYS_futex, &parent[1], FUTEX_WAIT, 0, &timeout, NULL, 0);
    CHECK(result == 0 || (result == -1 && errno == EAGAIN));
    int values[4] = {0};
    CHECK(pread(reader, values, sizeof(values), 0) == sizeof(values));
    CHECK(values[0] == 17 && values[1] == 43 && private[0] == 99);
    int value = 71, status;
    CHECK(pwrite(fd, &value, sizeof(value), 8) == sizeof(value));
    CHECK(write(done[1], "D", 1) == 1 && read(ready[0], &notice, 1) == 1 && notice == 'C');
    CHECK(kill(pid, SIGKILL) == 0 && waitpid(pid, &status, 0) == pid && WIFSIGNALED(status));
    CHECK(atomic_load(&parent[3]) == 87);
    CHECK(unlink(path) == 0 && msync(parent, 4096, MS_SYNC) == 0 && fsync(fd) == 0);
    CHECK(munmap(parent, 4096) == 0 && munmap(private, 4096) == 0 && close(reader) == 0 && close(fd) == 0);
    fd = open(alias, O_RDWR | O_APPEND);
    CHECK(fd >= 0 && lseek(fd, 2, SEEK_SET) == 2);
    CHECK(pwrite(fd, "+", 1, 0) == 1 && lseek(fd, 0, SEEK_CUR) == 2);
    CHECK(pread(fd, &notice, 1, 4096) == 1 && notice == '+');
    CHECK(pread(fd, values, sizeof(values), 0) == sizeof(values));
    CHECK(values[0] == 17 && values[1] == 43 && values[2] == 71 && values[3] == 87);
    CHECK(close(fd) == 0 && unlink(alias) == 0);
    puts("shared mappings, futex and cancelled writer passed");
    return 0;
}
