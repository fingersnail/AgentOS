#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/futex.h>
#include <pthread.h>
#include <sched.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>
#include "probe_threads.h"

enum { PAGE = 4096, MIB = 1 << 20, WRITERS = 3, MESSAGES = 24, FRAME = 4096 };
#define CHECK(expr) do { if (!(expr)) { dprintf(1, "failed %s errno=%d\n", #expr, errno); _exit(1); } } while (0)

static const char *mode, *file_prefix;
static atomic_int ready, start, finished;
static int workers, channel[2];
static volatile unsigned char *shared_pages;
static unsigned char io_bytes[MIB];

static void value(const char *key, uint64_t n) {
    printf("d53 value %s %llu\n", key, (unsigned long long)n);
}
static void wait_for(atomic_int *word, int target) {
    int old;
    while ((old = atomic_load(word)) < target) {
        long rc = syscall(SYS_futex, word, FUTEX_WAIT_PRIVATE, old, NULL, NULL, 0);
        CHECK(rc == 0 || errno == EAGAIN || errno == EINTR);
    }
}
static void advance(atomic_int *word) {
    atomic_fetch_add(word, 1);
    CHECK(syscall(SYS_futex, word, FUTEX_WAKE_PRIVATE, 32, NULL, NULL, 0) >= 0);
}
static volatile unsigned char *mapping(size_t bytes) {
    void *p = mmap(NULL, bytes, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (p == MAP_FAILED && !strcmp(mode, "unmap-1g") && (errno == EINVAL || errno == ENOMEM)) {
        dprintf(1, "1 GiB mapping prerequisite errno=%d\n", errno);
        _exit(77);
    }
    CHECK(p != MAP_FAILED);
    return p;
}
static void fill_pages(volatile unsigned char *p, size_t bytes) {
    for (size_t i = 0; i < bytes; i += PAGE) p[i] = (unsigned char)(1 + (i / PAGE) % 251);
    for (size_t i = 0; i < bytes; i += PAGE) CHECK(p[i] == (unsigned char)(1 + (i / PAGE) % 251));
}
__attribute__((noinline)) static unsigned stack_frames(unsigned depth) {
    volatile unsigned char page[PAGE];
    page[0] = depth % 239;
    page[PAGE - 1] = depth % 241;
    unsigned sum = depth == 1 ? 0 : stack_frames(depth-1);
    CHECK(page[0] == depth % 239 && page[PAGE - 1] == depth % 241);
    return sum + 1;
}
static int open_input(int lane) {
    char path[512];
    CHECK((size_t)snprintf(path,sizeof path,"%s%d",file_prefix,lane) < sizeof path);
    int fd = open(path, O_RDWR);
    CHECK(fd >= 0);
    return fd;
}
static void file_io(void) {
    int fd = open_input(0);
    struct stat st;
    CHECK(!fstat(fd, &st) && S_ISREG(st.st_mode));
    unsigned char expected = !strcmp(mode,"file-write") ? 0xb3 : 0x5a;
    memset(io_bytes, expected, sizeof io_bytes);
    ssize_t n;
    if (!strcmp(mode,"file-write")) {
        n = write(fd, io_bytes, sizeof io_bytes);
    } else {
        memset(io_bytes, 0, sizeof io_bytes);
        n = read(fd, io_bytes, sizeof io_bytes);
    }
    dprintf(1,"bytes %zd\n",n);
    CHECK(n == sizeof io_bytes);
    if (!strcmp(mode,"file-write")) {
        CHECK(lseek(fd,0,SEEK_SET) == 0);
        for (size_t i=0; i<sizeof io_bytes; i+=PAGE) {
            CHECK(read(fd,io_bytes+i,PAGE)==PAGE);
        }
    }
    for (size_t i=0; i<sizeof io_bytes; i++) CHECK(io_bytes[i]==expected);
    CHECK(!close(fd));
}
static void *write_frames(void *arg) {
    unsigned char message[FRAME];
    unsigned lane = (uintptr_t)arg;
    advance(&ready);
    wait_for(&start,1);
    for (unsigned seq=0; seq<MESSAGES; seq++) {
        memset(message, 1 + lane*MESSAGES + seq, sizeof message);
        struct iovec pieces[] = {{message, 137}, {message+137, 2039}, {message+2176, FRAME-2176}};
        CHECK(writev(channel[1], pieces, 3) == FRAME);
    }
    return NULL;
}
static void pipe_frames(void) {
    pthread_t threads[WRITERS];
    unsigned char seen[WRITERS*MESSAGES] = {0}, buf[FRAME];
    CHECK(!pipe(channel));
    for (uintptr_t i=0;i<WRITERS;i++) CHECK(!pthread_create(&threads[i],NULL,write_frames,(void *)i));
    wait_for(&ready, WRITERS);
    advance(&start);
    for (int i=0;i<WRITERS*MESSAGES;i++) {
        for (size_t used=0;used<FRAME;) {
            ssize_t n=read(channel[0],buf+used,FRAME-used);
            CHECK(n>0);
            used+=(size_t)n;
        }
        CHECK(buf[0]>0 && buf[0]<=sizeof seen && !seen[buf[0]-1]++);
        for (size_t j=1;j<FRAME;j++) CHECK(buf[j]==buf[0]);
    }
    for (int i=0;i<WRITERS;i++) CHECK(!pthread_join(threads[i],NULL));
}
static void *work(void *arg) {
    int lane=(uintptr_t)arg;
    if (!strcmp(mode, "tlb-visible")) {
        prefer_cpu(1);
        CHECK(current_cpu() == requested_cpu[1]);
    }
    advance(&ready);
    wait_for(&start,1);
    if (!strncmp(mode,"syscalls-",9)) {
        for (int i=0;i<256;i++) CHECK(syscall(SYS_getppid)>=0);
    } else if (!strncmp(mode,"faults-",7)) {
        fill_pages(shared_pages+lane*MIB,MIB);
    } else if (!strcmp(mode,"mixed")) {
        int fd=open_input(lane);
        for (int i=0;i<12;i++) {
            char out=(char)(lane*16+i), in=0;
            volatile unsigned char *p=mapping(PAGE);
            p[0]=out;
            CHECK(lseek(fd,0,SEEK_SET)==0 && write(fd,&out,1)==1);
            CHECK(lseek(fd,0,SEEK_SET)==0 && read(fd,&in,1)==1 && in==out && p[0]==(unsigned char)out);
            CHECK(!munmap((void *)p,PAGE));
        }
        CHECK(!close(fd));
    } else if (!strcmp(mode,"map-changes")) {
        volatile unsigned char *p=mapping(PAGE);
        CHECK(!mprotect((void *)p,PAGE,PROT_READ));
        CHECK(!mprotect((void *)p,PAGE,PROT_READ|PROT_WRITE));
        p[0]=42; CHECK(p[0]==42 && !munmap((void *)p,PAGE));
    } else if (!strcmp(mode,"fork-cow") || !strcmp(mode,"tlb-visible")) {
        unsigned char old=shared_pages[0];
        CHECK(old == 37);
        advance(&finished);
        wait_for(&start,2);
        CHECK(shared_pages[0] == 71);
        if (!strcmp(mode, "tlb-visible")) CHECK(current_cpu() == requested_cpu[1]);
    }
    return NULL;
}
static void threads(void) {
    pthread_t jobs[8];
    int faults=!strncmp(mode,"faults-",7), syscalls=!strncmp(mode,"syscalls-",9);
    if (faults) shared_pages=mapping((size_t)workers*MIB);
    int cow=!strcmp(mode,"fork-cow"), remap=!strcmp(mode,"tlb-visible");
    if (remap) select_cpus();
    if (cow||remap) { shared_pages=mapping(PAGE);shared_pages[0]=37; }
    for (uintptr_t i=0;i<(unsigned)workers;i++) CHECK(!pthread_create(&jobs[i],NULL,work,(void *)i));
    wait_for(&ready,workers);
    if (remap) { prefer_cpu(0); CHECK(current_cpu() == requested_cpu[0]); }
    uint64_t begin=now_ns();
    advance(&start);
    if (cow||remap) {
        wait_for(&finished,workers);
        if (cow) {
            int release[2]; CHECK(!pipe(release));
            pid_t child=fork(); CHECK(child>=0);
            if (!child) {
                unsigned char signal;
                CHECK(read(release[0],&signal,1)==1 && shared_pages[0]==37);
                shared_pages[0]=93; CHECK(shared_pages[0]==93);
                _exit(0);
            }
            // First and subsequent writes are measured separately with a live child.
            struct rusage first={0}, last={0};
            shared_pages[0]=71;
            int counted=!getrusage(RUSAGE_SELF,&first);
            for (int i=0;i<32;i++) shared_pages[0]=71;
            if (counted && !getrusage(RUSAGE_SELF,&last) && last.ru_minflt>=first.ru_minflt)
                value("repeat_write_minor_faults",last.ru_minflt-first.ru_minflt);
            CHECK(write(release[1],"g",1)==1);
            int status;
            CHECK(waitpid(child,&status,0)==child && WIFEXITED(status) && !WEXITSTATUS(status));
            CHECK(shared_pages[0]==71);
        } else {
            // The reader only uses the address after the replacement mapping is valid.
            void *address=(void *)shared_pages;
            CHECK(!munmap(address,PAGE));
            CHECK(mmap(address,PAGE,PROT_READ,MAP_FIXED|MAP_PRIVATE|MAP_ANONYMOUS,-1,0)==address);
            CHECK(shared_pages[0]==0);
            CHECK(!mprotect(address,PAGE,PROT_READ|PROT_WRITE));
            shared_pages[0]=71;
        }
        advance(&start);
    }
    for(int i=0;i<workers;i++) CHECK(!pthread_join(jobs[i],NULL));
    uint64_t ns=now_ns()-begin;
    if (faults||syscalls) {
        CHECK(ns>0);
        uint64_t n=(uint64_t)workers*256;
        value("operations",n); value("elapsed_ns",ns); value("operations_per_s",n*1000000000/ns);
    }
    if (faults||cow||remap) CHECK(!munmap((void *)shared_pages,faults?(size_t)workers*MIB:PAGE));
}
int main(int argc,char **argv) {
    CHECK(argc==3);
    mode=argv[1]; file_prefix=argv[2];
    if (!strcmp(mode,"map-64m") || !strcmp(mode,"map-1g") || !strcmp(mode,"unmap-1g")) {
        size_t n=!strcmp(mode,"map-64m") ? 64UL*MIB : 1024UL*MIB;
        volatile unsigned char *p=mapping(n);
        fill_pages(p,n);
        uint64_t begin=now_ns();
        CHECK(!munmap((void *)p,n));
        if (!strcmp(mode,"unmap-1g")) value("unmap_ns",now_ns()-begin);
    } else if (!strcmp(mode,"stack-4m")) CHECK(stack_frames(1024)==1024);
    else if (!strcmp(mode,"dontneed")) {
        volatile unsigned char *p=mapping(PAGE); memset((void *)p,23,PAGE);
        CHECK(!madvise((void *)p,PAGE,MADV_DONTNEED));
        for(size_t i=0;i<PAGE;i++) CHECK(p[i]==0);
    } else if (!strcmp(mode,"yield")) { int rc=sched_yield(); printf("sched_yield %d\n",rc); CHECK(!rc); }
    else if (!strncmp(mode,"file-",5)) file_io();
    else if (!strcmp(mode,"pipe-writev")) pipe_frames();
    else {
        const char *n=strrchr(mode,'-');
        workers=(!strncmp(mode,"syscalls-",9)||!strncmp(mode,"faults-",7)) ? atoi(n+1) : 2;
        CHECK(workers>=1 && workers<=8);
        CHECK(!strncmp(mode,"syscalls-",9)||!strncmp(mode,"faults-",7)||!strcmp(mode,"mixed")||
              !strcmp(mode,"thread-exit")||!strcmp(mode,"map-changes")||!strcmp(mode,"fork-cow")||!strcmp(mode,"tlb-visible"));
        threads();
    }
    printf("ok %s\n",mode);
    return 0;
}
