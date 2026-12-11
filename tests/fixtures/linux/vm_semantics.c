#define _GNU_SOURCE
#include <errno.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#define PG 4096
#define REQUIRE(expr) do { if (!(expr)) { dprintf(2, "%s failed (errno %d)\n", #expr, errno); exit(1); } } while (0)
static volatile unsigned char bss[3 * PG];
extern int fresh_stack_zero(void);

static unsigned char *pages(size_t count, int flags) {
    void *p = mmap(NULL, count * PG, PROT_READ | PROT_WRITE, flags | MAP_ANONYMOUS, -1, 0);
    REQUIRE(p != MAP_FAILED);
    return p;
}

static void zeros(volatile const unsigned char *p, size_t size) {
    for (size_t i = 0; i < size; i++) REQUIRE(p[i] == 0);
}

static void zero_pages(void) {
    REQUIRE(fresh_stack_zero());
    zeros(bss, sizeof bss);
    unsigned char *anon = pages(3, MAP_PRIVATE);
    zeros(anon, 3 * PG);
    REQUIRE(!munmap(anon, 3 * PG));
    uintptr_t old = (uintptr_t)syscall(SYS_brk, 0);
    uintptr_t start = (old + PG - 1) & ~(uintptr_t)(PG - 1);
    REQUIRE((uintptr_t)syscall(SYS_brk, start + PG * 2) == start + PG * 2);
    zeros((void *)start, 2 * PG);
    REQUIRE((uintptr_t)syscall(SYS_brk, old) == old);
}

static int residency(unsigned char *p, size_t n) {
    unsigned char vec[256];
    REQUIRE(n <= sizeof vec);
    if (mincore(p, n * PG, vec)) return -1;
    int total = 0;
    for (size_t i = 0; i < n; i++) total += vec[i] & 1;
    return total;
}

static void sparse(void) {
    unsigned char *p = pages(256, MAP_PRIVATE);
    int before = residency(p, 256);
    p[0] = 11; p[71 * PG] = 22; p[255 * PG] = 33;
    int after = residency(p, 256);
    if (after < 0) printf("reading sparse resident_pages=unavailable errno=%d touched=3\n", errno);
    else printf("reading sparse reserved=256 touched=3 before=%d resident_pages=%d ratio=%.3f\n", before, after, after / 3.0);
    REQUIRE(p[0] == 11 && p[71 * PG] == 22 && p[255 * PG] == 33);
    REQUIRE(!munmap(p, 256 * PG));
}

static void copy_on_write(int shared) {
    volatile unsigned char *p = pages(1, shared ? MAP_SHARED : MAP_PRIVATE);
    int ready[2], go[2], status;
    char byte = 'x';
    REQUIRE(pipe(ready) == 0 && pipe(go) == 0);
    p[0] = 10;
    pid_t child = fork();
    REQUIRE(child >= 0);
    if (child == 0) {
        REQUIRE(p[0] == 10);
        p[0] = 20;
        REQUIRE(write(ready[1], &byte, 1) == 1 && read(go[0], &byte, 1) == 1);
        _exit(p[0] == (shared ? 30 : 20) ? 0 : 2);
    }
    REQUIRE(read(ready[0], &byte, 1) == 1);
    REQUIRE(p[0] == (shared ? 20 : 10));
    p[0] = 30;
    REQUIRE(write(go[1], &byte, 1) == 1);
    REQUIRE(waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    REQUIRE(p[0] == 30);
}

static void exec_release(char *program) {
    unsigned char *p = pages(4, MAP_PRIVATE);
    for (int i = 0; i < 4; i++) p[i * PG] = (unsigned char)(i + 1);
    pid_t child = fork();
    REQUIRE(child >= 0);
    if (!child) {
        char addr[32];
        p[0] = 42;
        printf("reading before_exec private_mapping_resident=%d\n", residency(p, 4));
        snprintf(addr, sizeof addr, "%p", (void *)p);
        char *args[] = {program, "after-exec", addr, NULL};
        execv(program, args);
        _exit(3);
    }
    int status;
    REQUIRE(waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    for (int i = 0; i < 4; i++) REQUIRE(p[i * PG] == i + 1);
}

static void permissions(int unmap) {
    volatile unsigned char *p = pages(1, MAP_PRIVATE);
    p[0] = 17;
    pid_t child = fork();
    REQUIRE(child >= 0);
    if (!child) {
        if (unmap) {
            REQUIRE(munmap((void *)p, PG) == 0);
            (void)p[0];
        } else {
            REQUIRE(mprotect((void *)p, PG, PROT_READ) == 0);
            p[0] = 18;
        }
        _exit(4);
    }
    int status;
    REQUIRE(waitpid(child, &status, 0) == child);
    printf("reading %s wait_status=%d expected_signal=%d\n", unmap ? "unmap" : "protect", status, SIGSEGV);
    REQUIRE(WIFSIGNALED(status) && WTERMSIG(status) == SIGSEGV);
    REQUIRE(mprotect((void *)p, PG, PROT_READ) == 0);
    REQUIRE(p[0] == 17 && mprotect((void *)p, PG, PROT_READ | PROT_WRITE) == 0);
    p[0] = 19;
    REQUIRE(p[0] == 19);
}

int main(int argc, char **argv) {
    setvbuf(stdout, NULL, _IONBF, 0);
    REQUIRE(argc >= 2);
    char *mode = argv[1];
    if (!strcmp(mode, "zero")) zero_pages();
    else if (!strcmp(mode, "sparse")) sparse();
    else if (!strcmp(mode, "private")) copy_on_write(0);
    else if (!strcmp(mode, "shared")) copy_on_write(1);
    else if (!strcmp(mode, "exec")) exec_release(argv[0]);
    else if (!strcmp(mode, "after-exec")) {
        REQUIRE(argc == 3);
        unsigned char vec;
        uintptr_t old = (uintptr_t)strtoull(argv[2], NULL, 16);
        for (int page = 0; page < 4; page++) {
            void *addr = (void *)(old + page * PG);
            int queried = mincore(addr, PG, &vec);
            if (queried == -1 && errno == ENOSYS) {
                /* mprotect also reports ENOMEM for an unmapped virtual page. */
                queried = mprotect(addr, PG, PROT_READ);
            }
            REQUIRE(queried == -1 && errno == ENOMEM);
        }
        puts("reading after_exec old_mapping_pages=0");
        return 0;
    } else if (!strcmp(mode, "unmap")) permissions(1);
    else if (!strcmp(mode, "protect")) permissions(0);
    else return 2;
    printf("ok %s\n", mode);
    return 0;
}
