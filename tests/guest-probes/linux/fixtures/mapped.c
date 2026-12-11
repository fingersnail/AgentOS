#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <sched.h>
#include <stdint.h>
#include <stdlib.h>
#include <stdio.h>
#include <string.h>
#include <sys/auxv.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

struct binding { uint64_t slot, address, length; };
static struct binding region(const char *slot) {
    struct binding *table = (void *)getauxval(0x41530001);
    size_t count = getauxval(0x41530002);
    for (size_t i = 0; i < count; i++)
        if (table[i].slot == strtoul(slot, NULL, 10)) return table[i];
    _exit(91);
}
static int gate(const char *path) { return open(path, O_RDONLY) >= 0; }
static volatile sig_atomic_t signalled;
static void note_signal(int signal) { signalled = signal; }

static int grow_window(void) {
    int fd = open("/dev/shm/grow", O_RDWR);
    int alias = open("/dev/shm/grow-link", O_RDWR);
    int sync_pipe[2];
    if (fd < 0 || alias < 0 || pipe(sync_pipe)) return 80;
    volatile char *shared = mmap(NULL, 8192, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    volatile char *private = mmap(NULL, 8192, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
    if (shared == MAP_FAILED || private == MAP_FAILED || shared[0] != 'z') return 81;
    private[0] = 'p';
    pid_t child = fork();
    if (child < 0) return 82;
    if (child == 0) {
        char ready;
        close(sync_pipe[1]);
        if (read(sync_pipe[0], &ready, 1) != 1 || shared[4096] != 'b' || private[0] != 'p') _exit(83);
        shared[100] = 'c';
        _exit(0);
    }
    close(sync_pipe[0]);
    shared[0] = 'a';
    if (pwrite(fd, "g", 1, 8229) != 1 || fsync(fd) || pwrite(alias, "b", 1, 4096) != 1) return 84;
    char *later = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, alias, 4096);
    if (later == MAP_FAILED || later[0] != 'b' || write(sync_pipe[1], "!", 1) != 1) return 85;
    int status;
    if (waitpid(child, &status, 0) != child || !WIFEXITED(status) || WEXITSTATUS(status)) return 86;
    char byte, hole[38] = {0};
    if (pread(alias, &byte, 1, 100) != 1 || byte != 'c' || private[0] != 'p') return 87;
    if (pread(alias, hole, sizeof hole, 8192) != sizeof hole || hole[37] != 'g') return 88;
    for (size_t i = 0; i < 37; i++) if (hole[i] != 0) return 89;
    return fsync(alias) != 0;
}

static int rewrite_pages(int fd, unsigned char *bytes, size_t size) {
    int announced = 0;
    for (int i = 0;; i = !i) {
        memset(bytes, i ? 'A' : 'B', size);
        if (pwrite(fd, bytes, size, 0) != (ssize_t)size) return 73;
        if (!i && write(1, "r", 1) != 1) return 74;
        if (!announced) {
            announced = 1;
            if (sched_yield() != 0) return 74;
        }
    }
}

static int snapshot_writer(void) {
    unsigned char bytes[8192];
    memset(bytes, 'm', sizeof bytes);
    int fd = open("/dev/shm/live", O_RDWR);
    if (fd < 0 || pwrite(fd, bytes, sizeof bytes, 0) != sizeof bytes) return 70;
    unsigned char *map = mmap(NULL, sizeof bytes, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (map == MAP_FAILED) return 71;
    map[0] = 'x';
    map[4096] = 'y';
    if (!gate("/snapshot-continue")) return 72;
    return rewrite_pages(fd, bytes, sizeof bytes);
}

static int promoted_writer(void) {
    int fd = open("/ordinary/live", O_RDWR);
    if (fd < 0) return 75;
    volatile unsigned char *page = mmap(NULL, 8192, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (page == MAP_FAILED) return 76;
    page[0] = 'x';
    if (!gate("/promote-peer-done") || page[4096] != 'p') return 77;
    page[1] = 'y';
    if (!gate("/promote-copies-ready")) return 78;
    page[2] = '!';
    if (fsync(fd) || !gate("/promote-capture")) return 79;
    unsigned char bytes[8192];
    return rewrite_pages(fd, bytes, sizeof bytes);
}

static int promoted_peer(void) {
    int fd = open("/ordinary/alias", O_RDWR);
    char byte;
    return fd < 0 || pread(fd, &byte, 1, 0) != 1 || byte != 'x' ||
        pwrite(fd, "p", 1, 4096) != 1;
}

static int fork_writer(void) {
    int fd = open("/mapped", O_RDWR | O_TRUNC);
    int alias = dup(fd);
    if (fd < 0 || alias < 0 || signal(SIGUSR1, note_signal) == SIG_ERR) return 60;
    pid_t pid = fork();
    if (pid < 0) return 61;
    if (pid == 0) {
        struct stat st;
        int ok = fstat(fd, &st) == 0 && st.st_size == 0 && write(alias, "child", 5) == 5;
        kill(getppid(), SIGUSR1);
        _exit(ok ? 0 : 62);
    }
    // Let the child write before wait4 can publish the parent's truncation.
    while (!signalled) syscall(SYS_getpid);
    int status;
    if (waitpid(pid, &status, 0) != pid || !WIFEXITED(status) || WEXITSTATUS(status)) return 63;
    char bytes[5];
    return lseek(fd, 0, SEEK_CUR) == 5 && pread(fd, bytes, sizeof bytes, 0) == 5 &&
        memcmp(bytes, "child", 5) == 0 ? 0 : 64;
}

int main(int argc, char **argv) {
    if (argc < 3) return 90;
    if (!strcmp(argv[1], "fork-writer")) return fork_writer();
    if (!strcmp(argv[1], "snapshot-writer")) return snapshot_writer();
    if (!strcmp(argv[1], "promoted-writer")) return promoted_writer();
    if (!strcmp(argv[1], "promoted-peer")) return promoted_peer();
    if (!strcmp(argv[1], "grow-window")) return grow_window();
    if (!strcmp(argv[1], "signal")) return kill(atoi(argv[2]), SIGUSR1) == 0 ? 0 : 15;
    struct binding r = region(argv[2]);
    volatile unsigned char *p = (void *)r.address;
    char mode = argv[1][0];
    if (mode == 'c') {
        p[1] = 'X';
        if (write(1,"dirty",5) != 5 || sched_yield() != 0) return 92;
        for (;;) syscall(SYS_getpid);
    }
    if (mode == 't') { p[1] = 'T'; return 0; }
    if (mode == 'h') {
        p[0] = 'H';
        if (!gate("/holder-gate")) return 11;
        uintptr_t base = r.address & ~(uintptr_t)4095;
        if (munmap((void *)base, r.address - base + r.length)) return 16;
        return gate("/holder-alive") ? 0 : 17;
    }
    if (mode == 'w') {
        if (dprintf(1, "%ld\n", (long)getpid()) < 0 || fsync(1) != 0) return 12;
        if (signal(SIGUSR1, note_signal) == SIG_ERR || p[0] != 'H' || signalled != SIGUSR1) return 12;
        p[0] = 'W';
        return 0;
    }
    if (mode == 'a' || mode == 'b') {
        volatile unsigned char *other = (void *)region(argv[3]).address;
        p[2] = mode;
        if (mode == 'a' && !gate("/cycle-gate")) return 13;
        p[3] = mode;
        other[4] = mode;
        return 0;
    }
    int fd = open("/mapped", O_RDWR);
    if (fd < 0) return 2;
    if (mode == 'v') {
        char buf[8];
        if (ftruncate(fd, 7) || write(fd, "ab", 2) != 2 || pwrite(fd, "c", 1, 2) != 1 ||
            pread(fd, buf, sizeof buf, 0) != 7 || memcmp(buf, "abc", 3)) return 50;
        if (write(1, "pending", 7) != 7) return 51;
        // Let the stepped observer inspect buffered state before the binding wait.
        if (syscall(SYS_sched_yield) != 0) return 51;
        if (!gate("/vfs-sync")) return 52;
        if (pwrite(fd, "!", 1, 0) != 1 || write(2, "lost", 4) != 4) return 53;
        raise(SIGTERM);
        return 54;
    }
    if (mode == 'z') {
        if (pwrite(fd, "?", 1, 0) != 1) return 55;
        for (;;) if (write(1, ".", 1) != 1) return 56;
    }
    if (mode == 'm' || mode == 'e') {
        unsigned char *a = mmap(0,64,PROT_READ|PROT_WRITE,MAP_SHARED,fd,0);
        unsigned char *b = mmap(0,64,PROT_READ|PROT_WRITE,MAP_SHARED,fd,0);
        if (a == MAP_FAILED || b == MAP_FAILED) return 40;
        unsigned char *src = mode == 'm' ? (unsigned char *)p : a;
        unsigned char *dst = b + 1;
        src[0] = 'J';
        __asm__ volatile("movsb" : "+S"(src), "+D"(dst) : : "memory");
        if (mode == 'm' || a[1] != 'J' || b[1] != 'J') return 41;
        unsigned char *wide = mmap(0,4200,PROT_READ|PROT_WRITE,MAP_SHARED,fd,0);
        if (wide == MAP_FAILED) return 42;
        __asm__ volatile("movl $0x44434241, (%0)" : : "r"(wide+4094) : "memory");
        char bytes[4];
        return pread(fd,bytes,4,4094)==4 && memcmp(bytes,"ABCD",4)==0 ? 0 : 43;
    }
    if (mode == 'r') {
        int wo = open("/mapped",O_WRONLY);
        if (wo<0 || mmap(0,40,PROT_READ,MAP_PRIVATE,wo,0)!=MAP_FAILED || errno!=EACCES) return 34;
        volatile unsigned char *ro = mmap(0, 40, PROT_READ, MAP_SHARED, fd, 0);
        volatile unsigned char *priv = mmap(0, 40, PROT_READ|PROT_WRITE, MAP_PRIVATE, fd, 0);
        if (ro == MAP_FAILED || priv == MAP_FAILED || ro[9] != priv[9]) return 30;
        priv[9] = 'P';
        if (!gate("/read-gate") || ro[9] != 'N' || priv[9] != 'P') return 31;
        return 0;
    }
    if (mode == 'f') {
        unsigned char x = 'x';
        if (pread(fd,&x,1,0)!=1 || x!='H') return 32;
        return pwrite(fd,&x,1,0)==-1 && errno==EBUSY ? 0 : 33;
    }
    if (mode != 's' || (r.address & 4095) != 17 || r.length != 4200) return 3;
    if (p[-1] || p[r.length]) return 4;
    p[-1] = 11; p[r.length] = 22;
    p[0] = 'A'; p[4160] = 'B';
    volatile unsigned char *shared = mmap(0, 64, PROT_READ|PROT_WRITE, MAP_SHARED, fd, 0);
    if (shared == MAP_FAILED || shared[0] != 'A') return 5;
    shared[1] = 'C';
    unsigned char buf[2];
    if (pread(fd,buf,2,0)!=2 || memcmp(buf,"AC",2)) return 6;
    if (pwrite(fd,"D",1,2)!=1 || shared[2]!='D' || p[2]!='D') return 7;
    if (!gate("/mapping-gate")) return 8;
    shared[5] = 'M';
    if (msync((void*)shared,64,MS_SYNC) || msync((void*)shared,64,MS_SYNC)) return 9;
    p[6] = 'F';
    if (fsync(fd)) return 10;
    shared[7] = 'U';
    if (munmap((void*)shared,64)) return 14;
    p[8] = 'E';
    return 0;
}
