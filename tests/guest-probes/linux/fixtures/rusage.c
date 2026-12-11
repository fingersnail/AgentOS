#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#define CHECK(expr) do { if (!(expr)) { dprintf(2, "rusage failed at line %d\n", __LINE__); _exit(1); } } while (0)

static long faults(int who) {
    struct rusage usage;
    CHECK(getrusage(who, &usage) == 0);
    return usage.ru_minflt;
}

static long touch_pages(size_t count) {
    size_t stride = (size_t)sysconf(_SC_PAGESIZE);
    size_t len = count * stride;
    volatile char *p = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(p != MAP_FAILED);
    // A native host may otherwise coalesce several first writes into one fault.
    (void)madvise((void *)p, len, MADV_NOHUGEPAGE);
    long before = faults(RUSAGE_THREAD);
    for (size_t i = 0; i < len; i += stride) p[i] = 1;
    long first = faults(RUSAGE_THREAD);
    CHECK(first - before >= (long)count);
    for (size_t i = 0; i < len; i += stride) p[i] = 2;
    CHECK(faults(RUSAGE_THREAD) == first);
    CHECK(munmap((void *)p, len) == 0);
    return first;
}

static long worker_faults;

static void *worker(void *arg) {
    worker_faults = touch_pages(32);
    CHECK(faults(RUSAGE_SELF) >= *(long *)arg + worker_faults);
    return NULL;
}

int main(int argc, char **argv) {
    if (argc == 3) {
        long floor = strtol(argv[1], NULL, 10);
        long reaped = strtol(argv[2], NULL, 10);
        CHECK(floor >= 64 && faults(RUSAGE_SELF) >= floor);
        CHECK(reaped >= 16 && faults(RUSAGE_CHILDREN) == reaped);
        return 0;
    }
    struct rusage usage;
    CHECK(syscall(SYS_getrusage, 99, &usage) == -1 && errno == EINVAL);
    CHECK(syscall(SYS_getrusage, RUSAGE_SELF, NULL) == -1 && errno == EFAULT);

    long leader = touch_pages(256);
    pthread_t thread;
    CHECK(pthread_create(&thread, NULL, worker, &leader) == 0);
    CHECK(pthread_join(thread, NULL) == 0);
    CHECK(faults(RUSAGE_SELF) >= faults(RUSAGE_THREAD) + worker_faults);

    long parent = faults(RUSAGE_SELF);
    long children = faults(RUSAGE_CHILDREN);
    volatile unsigned char *shared = mmap(NULL, 4096, PROT_READ | PROT_WRITE,
                                          MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(shared != MAP_FAILED);
    *shared = 37;
    pid_t child = fork();
    CHECK(child >= 0);
    if (child == 0) {
        CHECK(faults(RUSAGE_SELF) < parent && faults(RUSAGE_CHILDREN) == 0);
        // Establish a resident, inherited page before the measured write.
        CHECK(*shared == 37);
        long before = faults(RUSAGE_THREAD);
        *shared = 71;
        long after = faults(RUSAGE_THREAD);
        CHECK(after == before + 1);
        *shared = 93;
        CHECK(faults(RUSAGE_THREAD) == after && *shared == 93);
        touch_pages(64);
        pid_t grandchild = fork();
        CHECK(grandchild >= 0);
        if (grandchild == 0) {
            touch_pages(16);
            _exit(0);
        }
        int status;
        CHECK(wait4(grandchild, &status, 0, &usage) == grandchild);
        CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0);
        CHECK(usage.ru_minflt >= 16 && faults(RUSAGE_CHILDREN) == usage.ru_minflt);
        char floor[32], reaped[32];
        snprintf(floor, sizeof floor, "%ld", faults(RUSAGE_SELF));
        snprintf(reaped, sizeof reaped, "%ld", usage.ru_minflt);
        execl("/proc/self/exe", argv[0], floor, reaped, (char *)NULL);
        _exit(2);
    }
    CHECK(faults(RUSAGE_CHILDREN) == children);
    int status;
    CHECK(wait4(child, &status, 0, &usage) == child);
    CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0);
    CHECK(*shared == 37 && munmap((void *)shared, 4096) == 0);
    CHECK(usage.ru_minflt >= 64 + 16 && faults(RUSAGE_CHILDREN) == children + usage.ru_minflt);
    CHECK(waitpid(child, NULL, WNOHANG) == -1 && errno == ECHILD);
    CHECK(faults(RUSAGE_CHILDREN) == children + usage.ru_minflt);
    puts("rusage ok");
    return 0;
}
