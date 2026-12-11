#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/select.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static volatile sig_atomic_t received, children;
static void record(int sig) {
    if (sig == SIGCHLD) ++children;
    else received = sig;
}
#define CHECK(expr) do { if (!(expr)) { dprintf(2, "line %d errno %d\n", __LINE__, errno); return 1; } } while (0)

int main(void) {
    struct sigaction sa = {.sa_handler = record, .sa_flags = SA_RESTART};
    sigemptyset(&sa.sa_mask);
    CHECK(sigaction(SIGUSR1, &sa, NULL) == 0 && sigaction(SIGCHLD, &sa, NULL) == 0);
    sigset_t mask;
    sigemptyset(&mask); sigaddset(&mask, SIGUSR1);
    CHECK(sigprocmask(SIG_BLOCK, &mask, NULL) == 0);
    CHECK(syscall(SYS_tgkill, getpid(), syscall(SYS_gettid), SIGUSR1) == 0 && !received);
    CHECK(sigprocmask(SIG_UNBLOCK, &mask, NULL) == 0 && received == SIGUSR1);
    int fd[2], status;
    CHECK(syscall(SYS_pipe, fd) == 0 && dup3(fd[0], 20, O_CLOEXEC) == 20);
    close(fd[0]); fd[0] = 20;
    struct pollfd pollfd = {fd[0], POLLIN, 0};
    CHECK(poll(&pollfd, 1, 1) == 0);
    const struct timespec delay = {0, 2000000};
    pid_t pid = fork();
    CHECK(pid >= 0);
    if (!pid) {
        close(fd[0]);
        if (clock_nanosleep(CLOCK_MONOTONIC, 0, &delay, NULL)) _exit(4);
        char block[4096] = {42};
        for (unsigned i = 0; i < 32; i++) if (write(fd[1], block, sizeof block) != sizeof block) _exit(5);
        _exit(6);
    }
    close(fd[1]);
    fd_set set;
    FD_ZERO(&set); FD_SET(fd[0], &set);
    CHECK(syscall(SYS_select, fd[0]+1, &set, NULL, NULL, NULL) == 1 && FD_ISSET(fd[0], &set));
    CHECK(ppoll(&pollfd, 1, &delay, NULL) == 1 && (pollfd.revents & POLLIN));
    char buffer[8192];
    ssize_t n, total = 0;
    while ((n = read(fd[0], buffer, sizeof buffer)) > 0) total += n;
    CHECK(n == 0 && total == 32*4096 && waitpid(pid, &status, 0) == pid && WEXITSTATUS(status) == 6 && children);
    close(fd[0]);
    CHECK(pipe2(fd, O_NONBLOCK) == 0 && read(fd[0], buffer, 1) == -1 && errno == EAGAIN);
    close(fd[0]);
    CHECK(sigaction(SIGPIPE, &sa, NULL) == 0 && write(fd[1], "x", 1) == -1 && errno == EPIPE && received == SIGPIPE);
    pid = fork(); CHECK(pid >= 0);
    if (!pid) { signal(SIGPIPE, SIG_DFL); _exit(write(fd[1], "x", 1) < 0 ? 7 : 8); }
    CHECK(waitpid(pid, &status, 0) == pid && WIFSIGNALED(status) && WTERMSIG(status) == SIGPIPE);
    close(fd[1]);
    received = 0;
    pid = fork(); CHECK(pid >= 0);
    if (!pid) { pid_t p = getppid(); nanosleep(&delay, NULL); _exit(kill(p, SIGUSR1) != 0); }
    struct timespec remaining, long_wait = {2, 0};
    CHECK(syscall(SYS_nanosleep, &long_wait, &remaining) == -1 && errno == EINTR && remaining.tv_sec < 2);
    CHECK(received == SIGUSR1 && waitpid(pid, &status, 0) == pid && WEXITSTATUS(status) == 0);
    /* Keep the child alive until its signal interrupts the parent's wait4. */
    sa.sa_flags = 0;
    CHECK(sigaction(SIGUSR2, &sa, NULL) == 0 && pipe(fd) == 0);
    pid = fork(); CHECK(pid >= 0);
    if (!pid) {
        close(fd[1]);
        struct pollfd ack = {fd[0], POLLIN, 0};
        for (int tries = 0; tries < 40; ++tries) {
            if (poll(&ack, 1, 10) > 0) _exit(read(fd[0], buffer, 1) == 1 ? 0 : 9);
            if (kill(getppid(), SIGUSR2)) _exit(10);
        }
        _exit(11);
    }
    close(fd[0]);
    CHECK(waitpid(pid, &status, 0) == -1 && errno == EINTR && received == SIGUSR2);
    CHECK(write(fd[1], "a", 1) == 1);
    do { n = waitpid(pid, &status, 0); } while (n < 0 && errno == EINTR);
    CHECK(n == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    close(fd[1]);
    puts("pipes, EOF, poll, select, sleep and signals ok");
    return 0;
}
