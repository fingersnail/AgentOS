#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <unistd.h>

#define CHECK(x) do { if (!(x)) { dprintf(2, "window check line %d errno %d\n", __LINE__, errno); _exit(1); } } while (0)
static void await_phase(_Atomic int *phase, int value) {
    while (atomic_load(phase) < value) sched_yield();
}
static int byte_at(int fd, off_t offset) {
    unsigned char value;
    CHECK(pread(fd, &value, 1, offset) == 1);
    return value;
}

int main(int argc, char **argv) {
    CHECK(argc == 3 || argc == 4);
    _Atomic int *phase = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    CHECK(phase != MAP_FAILED);
    pid_t child = fork();
    CHECK(child >= 0);
    if (!child) {
        await_phase(phase, 1);
        int fd = open(argv[1], O_RDWR);
        CHECK(fd >= 0 && byte_at(fd, 0) == 17);
        unsigned char *view = mmap(NULL, 256, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
        CHECK(view != MAP_FAILED && view[0] == 17);
        view[1] = 43;
        CHECK(fsync(fd) == 0 && byte_at(fd, 1) == 43);
        int source = argc == 4 ? open(argv[3], O_RDONLY) : -1;
        if (argc == 4) {
            CHECK(source >= 0 && byte_at(source, 17) == 0 && byte_at(source, 273) == 0);
        }
        atomic_store(phase, 2);
        await_phase(phase, 3);
        CHECK(view[2] == 55 && byte_at(fd, 8200) == 91);
        if (source >= 0) {
            CHECK(byte_at(source, 273) == 61 && byte_at(source, 17) == 0);
        }
        _exit(0);
    }
    int fd = open(argv[1], O_RDWR), other = open(argv[2], O_RDWR);
    CHECK(fd >= 0 && other >= 0);
    unsigned char *shared = mmap(NULL, 256, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    unsigned char *neighbor = mmap(NULL, 384, PROT_READ | PROT_WRITE, MAP_SHARED, other, 0);
    unsigned char *private = mmap(NULL, 256, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
    CHECK(shared != MAP_FAILED && neighbor != MAP_FAILED && private != MAP_FAILED);
    private[0] = 99;
    neighbor[0] = 61;
    shared[0] = 17;
    atomic_store(phase, 1);
    await_phase(phase, 2);
    CHECK(shared[1] == 43 && byte_at(fd, 1) == 43 && private[0] == 99 && private[1] == 0);
    CHECK(neighbor[0] == 61 && msync(neighbor, 384, MS_SYNC) == 0);
    unsigned char value = 55;
    CHECK(pwrite(fd, &value, 1, 2) == 1 && shared[2] == 55);
    value = 91;
    CHECK(pwrite(fd, &value, 1, 8200) == 1 && fsync(fd) == 0);
    atomic_store(phase, 3);
    int status;
    CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    puts("bounded file conversion, adjacent publication and growth passed");
    return 0;
}
