#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pty.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <sys/wait.h>
#include <termios.h>
#include <unistd.h>

#define CHECK(expr) do { if (!(expr)) { fprintf(stderr, "pty line %d errno %d\n", __LINE__, errno); return 1; } } while (0)

static int take(int fd, const char *expected) {
    size_t total = strlen(expected);
    char buf[128];
    if (total > sizeof(buf)) return 0;
    for (size_t offset = 0; offset < total;) {
        struct pollfd p = { .fd = fd, .events = POLLIN };
        if (poll(&p, 1, 5000) != 1) return 0;
        ssize_t n = read(fd, buf + offset, total - offset);
        if (n < 1) return 0;
        offset += (size_t)n;
    }
    return !memcmp(buf, expected, total);
}

static int pair_io(void) {
    int master = posix_openpt(O_RDWR | O_NOCTTY | O_CLOEXEC);
    CHECK(master >= 0 && grantpt(master) == 0);
    char name[64];
    CHECK(ptsname_r(master, name, sizeof(name)) == 0);
    int number;
    CHECK(ioctl(master, TIOCGPTN, &number) == 0 && number >= 0);
    errno = 0;
    CHECK(open(name, O_RDWR | O_NOCTTY) < 0 && errno == EIO);
    CHECK(unlockpt(master) == 0);
    int slave = open(name, O_RDWR | O_NOCTTY);
    CHECK(slave >= 0);
    struct stat st;
    CHECK(fstat(master, &st) == 0 && S_ISCHR(st.st_mode));
    CHECK(major(st.st_rdev) == 5 && minor(st.st_rdev) == 2);
    CHECK(stat(name, &st) == 0 && S_ISCHR(st.st_mode));
    CHECK(write(master, "az\177b", 4) == 4);
    struct pollfd p = { .fd = slave, .events = POLLIN };
    CHECK(poll(&p, 1, 0) == 0);
    CHECK(write(master, "\nc\n", 3) == 3);
    char data[32];
    CHECK(read(slave, data, sizeof(data)) == 3 && !memcmp(data, "ab\n", 3));
    CHECK(read(slave, data, sizeof(data)) == 2 && !memcmp(data, "c\n", 2));
    CHECK(take(master, "az\b \bb\r\nc\r\n"));
    struct termios term;
    CHECK(tcgetattr(slave, &term) == 0);
    cfmakeraw(&term);
    CHECK(tcsetattr(slave, TCSANOW, &term) == 0);
    CHECK(write(master, "q", 1) == 1 && take(slave, "q"));
    CHECK(write(slave, "r\n", 2) == 2 && take(master, "r\n"));
    struct winsize set = { .ws_row = 29, .ws_col = 91 }, got;
    CHECK(ioctl(master, TIOCSWINSZ, &set) == 0 && ioctl(slave, TIOCGWINSZ, &got) == 0);
    CHECK(got.ws_row == 29 && got.ws_col == 91);
    int held = dup(master);
    CHECK(held >= 0 && close(master) == 0 && stat(name, &st) == 0);
    CHECK(close(held) == 0 && stat(name, &st) < 0 && errno == ENOENT);
    CHECK(read(slave, data, 1) == 0 && write(slave, "!", 1) < 0 && errno == EIO);
    CHECK(close(slave) == 0);
    CHECK(openpty(&master, &slave, NULL, NULL, NULL) == 0);
    CHECK(close(slave) == 0 && read(master, data, 1) < 0 && errno == EIO);
    return close(master) != 0;
}

static volatile sig_atomic_t hung_up;
static void hangup(int sig) { hung_up = sig; }

static int child_session(int report) {
    if (!isatty(0) || tcgetsid(0) != getsid(0) || getsid(0) != getpid()) return 2;
    if (tcgetpgrp(0) != getpgrp() || tcsetpgrp(0, getpgrp()) != 0) return 3;
    struct termios term;
    if (tcgetattr(0, &term) < 0) return 4;
    term.c_lflag &= ~ECHO;
    if (tcsetattr(0, TCSANOW, &term) < 0 || write(1, "name?\n", 6) != 6) return 5;
    if (!take(0, "Ada\n") || signal(SIGHUP, hangup) == SIG_ERR) return 6;
    int ready[2];
    if (pipe(ready) < 0) return 7;
    pid_t foreground = fork();
    if (foreground < 0) return 8;
    if (foreground == 0) {
        close(ready[0]);
        if (setpgid(0, 0) || write(ready[1], "r", 1) != 1) _exit(9);
        close(ready[1]);
        while (!hung_up) sched_yield();
        _exit(hung_up != SIGHUP || write(report, "h", 1) != 1);
    }
    close(ready[1]);
    char marker;
    if (read(ready[0], &marker, 1) != 1 || getpgid(foreground) != foreground) return 10;
    close(ready[0]);
    if (tcsetpgrp(0, foreground) || tcgetpgrp(0) != foreground) return 11;
    close(report);
    if (write(2, "hello Ada\n", 10) != 10) return 12;
    while (!hung_up) sched_yield();
    int status;
    // Linux delivers a terminal hangup to the session leader; its exit can
    // complete hangup delivery to the foreground process group.
    if (waitpid(foreground, &status, WNOHANG) < 0) return 13;
    return hung_up != SIGHUP;
}

static int missing(const char *path) {
    struct stat st;
    return stat(path, &st) < 0 && errno == ENOENT;
}

static int detach_session(void) {
    int master, slave, status;
    CHECK(setsid() == getpid());
    CHECK(openpty(&master, &slave, NULL, NULL, NULL) == 0);
    CHECK(signal(SIGHUP, SIG_IGN) != SIG_ERR && ioctl(slave, TIOCSCTTY, 0) == 0);
    CHECK(ioctl(master, TIOCNOTTY, 0) == -1 && errno == ENOTTY);
    CHECK(tcgetsid(slave) == getsid(0));

    pid_t member = fork();
    CHECK(member >= 0);
    if (!member) {
        if (ioctl(slave, TIOCNOTTY, 0) < 0) _exit(1);
        _exit(tcgetsid(slave) != -1 || errno != ENOTTY);
    }
    CHECK(waitpid(member, &status, 0) == member && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    CHECK(tcgetsid(slave) == getsid(0));
    CHECK(ioctl(slave, TIOCNOTTY, 0) == 0);
    CHECK(tcgetsid(slave) == -1 && errno == ENOTTY);
    CHECK(ioctl(slave, TIOCSCTTY, 0) == 0 && tcgetsid(slave) == getsid(0));
    CHECK(close(slave) == 0 && close(master) == 0);
    return 0;
}

static int namespace_case(const char *role) {
    int master, slave, other, other_slave;
    struct stat st;
    char name[64], other_name[64], marker;
    if (!strcmp(role, "occupied")) {
        int file = open("/dev/ptmx", O_RDONLY);
        CHECK(file >= 0 && fstat(file, &st) == 0 && S_ISREG(st.st_mode));
        CHECK(read(file, &marker, 1) == 1 && marker == 'u');
        return close(file) < 0;
    }
    if (!strcmp(role, "copy")) {
        CHECK(stat("/dev/ptmx", &st) == 0 && S_ISCHR(st.st_mode));
        CHECK(missing("/dev/pts/0") && missing("/dev/pts/1"));
    }
    CHECK(openpty(&master, &slave, name, NULL, NULL) == 0 && !strcmp(name, "/dev/pts/0"));
    if (!strcmp(role, "source")) {
        CHECK(openpty(&other, &other_slave, other_name, NULL, NULL) == 0 && !strcmp(other_name, "/dev/pts/1"));
        CHECK(write(master, "source\n", 7) == 7);
        int gate = open("/pty-synchronize", O_RDONLY);
        CHECK(gate >= 0 && close(gate) == 0);
        CHECK(take(slave, "source\n") && stat(other_name, &st) == 0);
        CHECK(close(other) == 0 && close(other_slave) == 0);
    } else {
        struct pollfd check = { .fd = slave, .events = POLLIN };
        CHECK(poll(&check, 1, 0) == 0 && missing("/dev/pts/1"));
        CHECK(write(master, "child\n", 6) == 6 && take(slave, "child\n"));
    }
    CHECK(close(master) == 0 && missing("/dev/pts/0") && close(slave) == 0);
    CHECK(openpty(&master, &slave, name, NULL, NULL) == 0 && !strcmp(name, "/dev/pts/0"));
    CHECK(close(master) == 0 && close(slave) == 0);
    return 0;
}

int main(int argc, char **argv) {
    if (argc == 3 && !strcmp(argv[1], "inherited-slave")) {
        return write(atoi(argv[2]), "exec\n", 5) != 5;
    }
    if (argc == 2) return namespace_case(argv[1]);
    CHECK(pair_io() == 0);
    int master, status, report[2];
    pid_t child = fork();
    CHECK(child >= 0);
    if (!child) _exit(detach_session());
    CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    CHECK(pipe(report) == 0);
    child = forkpty(&master, NULL, NULL, NULL);
    CHECK(child >= 0);
    if (!child) {
        close(report[0]);
        _exit(child_session(report[1]));
    }
    CHECK(close(report[1]) == 0);
    CHECK(take(master, "name?\r\n"));
    CHECK(write(master, "Ada\n", 4) == 4 && take(master, "hello Ada\r\n"));
    CHECK(close(master) == 0 && waitpid(child, &status, 0) == child);
    CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0);
    CHECK(take(report[0], "h") && close(report[0]) == 0);
    int slave;
    CHECK(openpty(&master, &slave, NULL, NULL, NULL) == 0);
    char number[20];
    snprintf(number, sizeof(number), "%d", slave);
    CHECK(fcntl(slave, F_SETFD, 0) == 0);
    child = fork();
    CHECK(child >= 0);
    if (!child) {
        execl("/proc/self/exe", "pty", "inherited-slave", number, (char *)NULL);
        _exit(20);
    }
    CHECK(close(slave) == 0 && take(master, "exec\r\n") && close(master) == 0);
    CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    puts("openpty, canonical and raw I/O, forkpty session, foreground hangup and exec ok");
    return 0;
}
