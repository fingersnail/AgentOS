#define _GNU_SOURCE
#include <elf.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/auxv.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

/* Resolve both exports exactly as an ELF client would, without depending on
 * the host libc's choice of symbol or its fallback to raw system calls. */
static void *lookup(const char *name) {
    uintptr_t base = getauxval(AT_SYSINFO_EHDR);
    if (!base) return NULL;
    const Elf64_Ehdr *eh = (void *)base;
    const Elf64_Phdr *ph = (void *)(base + eh->e_phoff);
    for (unsigned i = 0; i < eh->e_phnum; ++i) {
        if (ph[i].p_type != PT_DYNAMIC) continue;
        const Elf64_Dyn *d = (void *)(base + ph[i].p_vaddr);
        const char *strings = NULL;
        const Elf64_Sym *symbols = NULL;
        unsigned count = 0;
        for (; d->d_tag != DT_NULL; ++d) {
            void *p = (void *)(base + d->d_un.d_ptr);
            if (d->d_tag == DT_STRTAB) strings = p;
            if (d->d_tag == DT_SYMTAB) symbols = p;
            if (d->d_tag == DT_HASH) count = ((uint32_t *)p)[1];
        }
        if (!strings || !symbols) return NULL;
        for (unsigned j = 0; j < count; ++j) {
            if (strcmp(name, strings + symbols[j].st_name) == 0)
                return (void *)(base + symbols[j].st_value);
        }
    }
    return NULL;
}

static uint64_t ns(struct timespec t) {
    return (uint64_t)t.tv_sec * 1000000000 + t.tv_nsec;
}

static int clocks(void) {
    int (*clock_fast)(int, struct timespec *) = lookup("__vdso_clock_gettime");
    int (*time_fast)(struct timeval *, struct timezone *) = lookup("__vdso_gettimeofday");
    if (!clock_fast || !time_fast) return 1;
    const int ids[] = {0, 1, 4, 6, 7};
    struct timespec before, after, measured;
    for (unsigned i = 0; i < sizeof(ids)/sizeof(*ids); ++i) {
        for (int j = 0; j < 10; ++j) {
            if (syscall(SYS_clock_gettime, ids[i], &before) ||
                clock_fast(ids[i], &measured) ||
                syscall(SYS_clock_gettime, ids[i], &after)) return 2;
            if (measured.tv_nsec < 0 || measured.tv_nsec >= 1000000000 ||
                ns(before) > ns(measured) || ns(measured) > ns(after)) return 3;
        }
    }
    if (clock_fast(-1, &measured) != -22) return 4;
    struct timeval tv;
    struct timezone tz = {1, 1};
    if (syscall(SYS_clock_gettime, 0, &before) || time_fast(&tv, &tz) ||
        syscall(SYS_clock_gettime, 0, &after)) return 5;
    uint64_t us = (uint64_t)tv.tv_sec * 1000000 + tv.tv_usec;
    if (us < ns(before)/1000 || us > ns(after)/1000 || tz.tz_minuteswest || tz.tz_dsttime)
        return 6;
    return time_fast(NULL, NULL) != 0;
}

int main(void) {
    int rc = clocks();
    if (rc) return rc;
    pid_t parent = getpid();
    pid_t child = fork();
    if (child < 0) return 7;
    if (!child) _exit(getpid() == parent ? 8 : clocks());
    int status;
    if (waitpid(child, &status, 0) != child || !WIFEXITED(status)) return 9;
    if (WEXITSTATUS(status)) return WEXITSTATUS(status);
    puts("ok vdso");
    return 0;
}
