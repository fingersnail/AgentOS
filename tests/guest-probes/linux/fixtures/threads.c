#define _GNU_SOURCE
#include <errno.h>
#include <linux/futex.h>
#include <pthread.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdio.h>
#include <string.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

enum { N = 3, LOOPS = 200 };
static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t changed = PTHREAD_COND_INITIALIZER;
static int ready, go, sum, parent, finish_group;
static int tids[N];
static _Thread_local int local;
static _Atomic int signal_tid;
static _Atomic unsigned progress[2];
static void handler(int sig) { if (sig == SIGUSR1) atomic_store(&signal_tid, syscall(SYS_gettid)); }

/* Both workers need a runnable stretch outside the mutex and the syscall
   gate. A single CPU can complete each exchange by normal time slicing. The
   two-CPU scenario still checks actual concurrent entries to the same mm. */
static void exchange(unsigned i) {
    for (unsigned step = 1; step <= 32; ++step) {
        atomic_store_explicit(&progress[i], step, memory_order_release);
        while (atomic_load_explicit(&progress[1 - i], memory_order_acquire) < step)
            __builtin_ia32_pause();
    }
}

static void *worker(void *value) {
    int i = (int)(long)value;
    sigset_t mask;
    sigemptyset(&mask); sigaddset(&mask, SIGUSR1);
    if (i == 1 && pthread_sigmask(SIG_UNBLOCK, &mask, NULL)) return (void *)1;
    pthread_mutex_lock(&lock);
    tids[i] = syscall(SYS_gettid);
    local = i + 10;
    ++ready;
    pthread_cond_broadcast(&changed);
    while (!go) pthread_cond_wait(&changed, &lock);
    pthread_mutex_unlock(&lock);
    if (finish_group && i == 1) {
        if (write(1, "group exited\n", 13) != 13) _exit(3);
        _exit(0);
    }
    if (!finish_group && i < 2) exchange(i);
    for (int j = 0; j < LOOPS; ++j) {
        pthread_mutex_lock(&lock);
        sum += i + 1;
        pthread_mutex_unlock(&lock);
    }
    return (void *)(long)(local != i + 10 || getpid() != parent);
}

int main(int argc, char **argv) {
    parent = getpid();
    finish_group = argc > 1 && !strcmp(argv[1], "exit-group");
    struct sigaction sa = {.sa_handler = handler, .sa_flags = SA_RESTART};
    sigemptyset(&sa.sa_mask);
    if (sigaction(SIGUSR1, &sa, NULL)) return 1;
    sigset_t mask;
    sigemptyset(&mask); sigaddset(&mask, SIGUSR1);
    if (pthread_sigmask(SIG_BLOCK, &mask, NULL)) return 2;
    pthread_t threads[N];
    for (long i = 0; i < N; ++i) {
        int err = pthread_create(&threads[i], NULL, worker, (void *)i);
        if (err) { printf("pthread_create %d\n", err); return 3; }
    }
    pthread_mutex_lock(&lock);
    while (ready < N) pthread_cond_wait(&changed, &lock);
    if (argc > 1 && !strcmp(argv[1], "cancel")) {
        if (write(1, "ready\n", 6) != 6) return 9;
        /* Terminals and host pipes may reject fsync; a guest region must publish. */
        if (fsync(1) < 0 && errno != EINVAL && errno != EROFS) return 9;
        for (;;) pthread_cond_wait(&changed, &lock);
    }
    if (syscall(SYS_tgkill, parent, tids[1], SIGUSR1)) return 4;
    go = 1;
    pthread_cond_broadcast(&changed);
    pthread_mutex_unlock(&lock);
    for (int i = 0; i < N; ++i) {
        void *result;
        if (pthread_join(threads[i], &result) || result != NULL || tids[i] == parent) return 5;
    }
    if (sum != 1200 || tids[0] == tids[1] || tids[0] == tids[2] || tids[1] == tids[2] ||
        atomic_load(&signal_tid) != tids[1]) return 6;
    int word = 0;
    struct timespec timeout = {0, 3000000};
    if (syscall(SYS_futex, &word, FUTEX_WAIT_PRIVATE, 1, NULL, NULL, 0) != -1 || errno != EAGAIN) return 7;
    if (syscall(SYS_futex, &word, FUTEX_WAIT_PRIVATE, 0, &timeout, NULL, 0) != -1 || errno != ETIMEDOUT) return 8;
    for (int i = 0; i < 2; ++i) {
        int flags = FUTEX_WAIT_BITSET_PRIVATE | (i ? FUTEX_CLOCK_REALTIME : 0);
        if (clock_gettime(i ? CLOCK_REALTIME : CLOCK_MONOTONIC, &timeout)) return 10;
        timeout.tv_nsec += 2000000;
        if (timeout.tv_nsec >= 1000000000) { ++timeout.tv_sec; timeout.tv_nsec -= 1000000000; }
        if (syscall(SYS_futex, &word, flags, 0, &timeout, NULL, 1) != -1 || errno != ETIMEDOUT) return 11;
    }
    printf("threads=%d sum=%d tls and signals ok\n", N, sum);
    return 0;
}
