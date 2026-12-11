#define _GNU_SOURCE
#include <signal.h>
#include <errno.h>
#include <dirent.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/sysmacros.h>
#include <fcntl.h>
#include <sched.h>
#include <spawn.h>
#include <sys/wait.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/uio.h>
#include <unistd.h>

enum { page = 4096 };
static unsigned char payload[3 * 65536 + 17];

static int large_map(void) {
    size_t size = 64u << 20;
    volatile unsigned char *p = mmap(NULL, size, PROT_READ | PROT_WRITE,
                                     MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (p == MAP_FAILED) return 1;
    p[0] = 7;
    p[size - 1] = 9;
    printf("first=%u last=%u\n", p[0], p[size - 1]);
    return munmap((void *)p, size) != 0;
}

__attribute__((noinline)) static unsigned touch_stack(unsigned depth) {
    volatile unsigned char local[page];
    local[0] = depth;
    local[page - 1] = 1;
    unsigned rest = depth ? touch_stack(depth - 1) : 0;
    return rest + local[0] + local[page - 1];
}

static int advice(void) {
    unsigned char *p = mmap(NULL, 4 * page, PROT_READ | PROT_WRITE,
                            MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (p == MAP_FAILED) return 1;
    memset(p, 73, 4 * page);
    if (madvise(p + page, page + 1, MADV_DONTNEED)) return 2;
    for (size_t i = 0; i < 4 * page; ++i) {
        if (p[i] != (i < page || i >= 3 * page ? 73 : 0)) return 3;
    }
    if (madvise(p, page, 0x7fffffff) != -1 || errno != EINVAL) return 4;
    if (madvise(p + 1, page, MADV_DONTNEED) != -1 || errno != EINVAL) return 5;
    if (munmap(p + page, page)) return 6;
    if (madvise(p, 4 * page, MADV_DONTNEED) != -1 || errno != ENOMEM) return 7;
    if (p[0] || p[3 * page]) return 8;
    puts("discarded two pages; neighbours intact; invalid arguments rejected");
    return munmap(p, 4 * page) != 0;
}

static int regular(const char *path) {
    int fd = open(path, O_RDWR | O_TRUNC);
    if (fd < 0) return 1;
    for (size_t i = 0; i < sizeof(payload); ++i) payload[i] = (unsigned char)(i * 3);
    ssize_t w = write(fd, payload, sizeof(payload));
    if (w != sizeof(payload) || lseek(fd, 0, SEEK_SET) != 0) return 2;
    memset(payload, 0, sizeof(payload));
    ssize_t n = read(fd, payload, sizeof(payload));
    if (n != w) return 3;
    for (size_t i = 0; i < sizeof(payload); ++i)
        if (payload[i] != (unsigned char)(i * 3)) return 4;
    printf("wrote=%zd read=%zd eof=%zd\n", w, n, read(fd, payload, 1));
    return close(fd) != 0;
}

static int pipe_vectors(void) {
    int fd[2];
    if (pipe2(fd, O_NONBLOCK)) return 1;
    while (write(fd[1], payload, page) == page) {}
    if (errno != EAGAIN || read(fd[0], payload, page) != page) return 2;
    if (write(fd[1], payload, 3 * page / 4) != 3 * page / 4) return 3;
    struct iovec v[] = {{payload, 512}, {payload + 512, 1024}};
    if (writev(fd[1], v, 2) != -1 || errno != EAGAIN) return 4;
    if (read(fd[0], payload, page) <= 0) return 5;
    if (writev(fd[1], v, 2) != 1536) return 6;
    puts("atomic retry wrote 1536");
    return 0;
}

static int spawn_process(void) {
    char *args[] = {"syscall-cases", "spawn-child", NULL};
    pid_t child;
    int status;
    posix_spawnattr_t attr;
    if (posix_spawnattr_init(&attr) || posix_spawnattr_setflags(&attr, POSIX_SPAWN_RESETIDS))
        return 1;
    int error = posix_spawn(&child, "/proc/self/exe", NULL, &attr, args, environ);
    posix_spawnattr_destroy(&attr);
    if (error) {
        fprintf(stderr, "posix_spawn: %s\n", strerror(error));
        return 1;
    }
    if (waitpid(child, &status, 0) != child || !WIFEXITED(status) || WEXITSTATUS(status) != 23)
        return 2;

    // glibc returns the child's exec errno through their shared address space.
    char missing[] = "/tmp/spawn-missing-XXXXXX";
    int file = mkstemp(missing);
    if (file < 0 || close(file) || unlink(missing)) return 3;
    if (posix_spawn(&child, missing, NULL, NULL, args, environ) != ENOENT) return 4;
    puts("spawned child exited 23; missing program returned ENOENT");
    return 0;
}

static unsigned char signal_stack[65536];
static volatile sig_atomic_t handler_result;
static const unsigned autodisarm = 1u << 31;

static void on_alternate_stack(int signo) {
    volatile unsigned char local = 0;
    uintptr_t here = (uintptr_t)&local, begin = (uintptr_t)signal_stack;
    stack_t old, disable = {.ss_flags = SS_DISABLE};
    if (here < begin || here >= begin + sizeof(signal_stack) || sigaltstack(NULL, &old)) return;
    if (old.ss_flags == SS_DISABLE) {
        handler_result = 2;
    } else if (old.ss_flags == SS_ONSTACK && sigaltstack(&disable, NULL) == -1 && errno == EPERM) {
        handler_result = 1;
    }
    (void)signo;
}

static int alternate_stack(void) {
    struct sigaction act = {.sa_handler = on_alternate_stack, .sa_flags = SA_ONSTACK};
    stack_t old, stack = {.ss_sp = signal_stack, .ss_size = sizeof(signal_stack)};
    if (sigaltstack(NULL, &old) || old.ss_flags != SS_DISABLE) return 1;
    if (sigemptyset(&act.sa_mask) || sigaction(SIGUSR1, &act, NULL)) return 2;
    if (sigaltstack(&stack, NULL) || raise(SIGUSR1) || handler_result != 1) return 3;
    stack.ss_flags = (int)autodisarm;
    if (sigaltstack(&stack, NULL) || raise(SIGUSR1) || handler_result != 2) return 4;
    if (sigaltstack(NULL, &old) || (unsigned)old.ss_flags != autodisarm ||
        old.ss_sp != signal_stack || old.ss_size != sizeof(signal_stack)) return 5;
    stack.ss_flags = SS_DISABLE;
    if (sigaltstack(&stack, NULL) || sigaltstack(NULL, &old) || old.ss_flags != SS_DISABLE) return 6;
    puts("alternate signal stack and automatic restore passed");
    return 0;
}

static int entropy_devices(void) {
    const char *paths[] = {"/dev/random", "/dev/urandom"};
    for (int i = 0; i < 2; i++) {
        unsigned char first[64], second[64];
        struct stat info;
        int fd = open(paths[i], O_RDONLY | O_NONBLOCK | O_CLOEXEC);
        if (fd < 0 || fstat(fd, &info) || !S_ISCHR(info.st_mode)
                || major(info.st_rdev) != 1 || minor(info.st_rdev) != (unsigned int)(8 + i)) return 1;
        if (read(fd, first, sizeof(first)) != sizeof(first)) return 2;
        int other = dup(fd);
        if (other < 0 || close(fd) || read(other, second, sizeof(second)) != sizeof(second)
                || memcmp(first, second, sizeof(first)) == 0 || close(other)) return 3;
        if (stat(paths[i], &info) || !S_ISCHR(info.st_mode)) return 4;
    }
    puts("read distinct bytes from character devices 1:8 and 1:9");
    return 0;
}

static int directory_inodes(void) {
    char root[] = "/tmp/linux-dirs-XXXXXX";
    struct stat parent, first, second, current;
    struct statx sx;
    if (!mkdtemp(root)) return 1;
    int dir = open(root, O_RDONLY | O_DIRECTORY);
    if (dir < 0 || mkdirat(dir, "first", 0700) || mkdirat(dir, "second", 0700)) return 2;
    int held = openat(dir, "first", O_RDONLY | O_DIRECTORY);
    if (held < 0 || fstat(dir, &parent) || fstat(held, &first) || fstatat(dir, "second", &second, 0)) return 3;
    if (first.st_ino == second.st_ino || (parent.st_nlink != 1 && parent.st_nlink != 4)) return 4;
    if (statx(dir, "first", 0, STATX_INO, &sx) || sx.stx_ino != first.st_ino) return 5;
    int file = openat(held, "file", O_CREAT | O_EXCL | O_RDWR, 0600);
    if (file < 0 || close(file) || linkat(held, "file", held, "alias", 0)) return 6;
    if (renameat(dir, "first", dir, "moved") || fstat(held, &current) || current.st_ino != first.st_ino) return 7;
    if (fstatat(dir, "moved", &current, AT_SYMLINK_NOFOLLOW) || current.st_ino != first.st_ino) return 8;
    DIR *stream = fdopendir(dup(held));
    int seen = 0;
    if (!stream) return 9;
    struct dirent *entry;
    while ((entry = readdir(stream))) {
        if (fstatat(held, entry->d_name, &current, AT_SYMLINK_NOFOLLOW) || current.st_ino != entry->d_ino) return 10;
        if (!strcmp(entry->d_name, ".")) seen |= current.st_ino == first.st_ino ? 1 : 0;
        if (!strcmp(entry->d_name, "..")) seen |= current.st_ino == parent.st_ino ? 2 : 0;
        if (!strcmp(entry->d_name, "file")) seen |= 4;
        if (!strcmp(entry->d_name, "alias")) seen |= 8;
    }
    if (closedir(stream) || seen != 15) return 11;
    if (unlinkat(held, "file", 0) || unlinkat(held, "alias", 0) || unlinkat(dir, "moved", AT_REMOVEDIR)) return 12;
    if (fstat(held, &current) || current.st_ino != first.st_ino) return 13;
    if (mkdirat(dir, "moved", 0700) || fstatat(dir, "moved", &current, 0) || current.st_ino == first.st_ino) return 14;
    if (close(held) || unlinkat(dir, "moved", AT_REMOVEDIR) || unlinkat(dir, "second", AT_REMOVEDIR)
        || close(dir) || rmdir(root)) return 15;
    int pts = open("/dev/pts", O_RDONLY | O_DIRECTORY);
    if (pts < 0 || fstat(pts, &first) || stat("/dev/pts", &second) || stat("/", &parent)) return 16;
    if (first.st_dev != second.st_dev || first.st_ino != second.st_ino ||
        (first.st_dev == parent.st_dev && first.st_ino == parent.st_ino) || close(pts)) return 17;
    puts("directory identities agree across stat, statx, enumeration, rename and removal");
    return 0;
}

static int file_symlinks(void) {
    char root[] = "/tmp/linux-symlinks-XXXXXX";
    char buf[32] = {0};
    struct stat st;
    if (!mkdtemp(root)) return 1;
    int dir = open(root, O_RDONLY | O_DIRECTORY);
    if (dir < 0 || mkdirat(dir, "real", 0700) || mkdirat(dir, "real/deep", 0700)) return 2;
    int fd = openat(dir, "real/marker", O_CREAT | O_EXCL | O_RDWR, 0600);
    if (fd < 0 || write(fd, "x", 1) != 1 || close(fd)) return 3;
    cpu_set_t available, selected;
    if (sched_getaffinity(0, sizeof(available), &available)) return 20;
    int first = -1, last = -1;
    for (int cpu = 0; cpu < CPU_SETSIZE; ++cpu) {
        if (!CPU_ISSET(cpu, &available)) continue;
        if (first < 0) first = cpu;
        last = cpu;
    }
    if (first < 0) return 21;
    pid_t writer = fork();
    if (writer < 0) return 22;
    CPU_ZERO(&selected);
    CPU_SET(writer ? first : last, &selected);
    if (sched_setaffinity(0, sizeof(selected), &selected)) return 23;
    if (writer == 0) _exit(symlinkat("real/deep", dir, "jump") != 0);
    int status;
    if (waitpid(writer, &status, 0) != writer || !WIFEXITED(status) || WEXITSTATUS(status)) return 4;
    if (readlinkat(dir, "jump", buf, 4) != 4 || memcmp(buf, "real", 4) || buf[4]) return 5;
    if (fstatat(dir, "jump", &st, AT_SYMLINK_NOFOLLOW) || !S_ISLNK(st.st_mode) || st.st_size != 9) return 6;
    ino_t inode = st.st_ino;
    struct timespec times[2] = {{1234, 5}, {2345, 6}};
    if (utimensat(dir, "jump", times, AT_SYMLINK_NOFOLLOW)
        || fstatat(dir, "jump", &st, AT_SYMLINK_NOFOLLOW) || st.st_mtim.tv_sec != 2345) return 18;
    if (unlinkat(dir, "jump/", 0) != -1 || errno != ENOTDIR) return 19;
    fd = openat(dir, "jump/../marker", O_RDONLY);
    if (fd < 0 || read(fd, buf, 1) != 1 || buf[0] != 'x' || close(fd)) return 7;
    if (openat(dir, "jump", O_RDONLY | O_NOFOLLOW) >= 0 || errno != ELOOP) return 8;
    if (symlinkat(root, dir, "absolute") || fstatat(dir, "absolute/real", &st, 0) || !S_ISDIR(st.st_mode)) return 9;
    if (symlinkat("cycle", dir, "cycle") || openat(dir, "cycle", O_RDONLY) >= 0 || errno != ELOOP) return 10;
    if (symlinkat("missing", dir, "dangling") || fstatat(dir, "dangling", &st, 0) != -1 || errno != ENOENT) return 11;
    if (symlinkat("x", dir, "dangling") != -1 || errno != EEXIST) return 12;
    if (mkdirat(dir, "jump/new//", 0700) || fstatat(dir, "real/deep/new", &st, 0)
        || !S_ISDIR(st.st_mode) || unlinkat(dir, "real/deep/new", AT_REMOVEDIR)) return 24;
    if (mkdirat(dir, "dangling/", 0700) != -1 || errno != EEXIST) return 25;
    if (mkdirat(dir, "real/marker/", 0700) != -1 || errno != EEXIST) return 26;
    if (mkdirat(dir, "absent/./", 0700) != -1 || errno != ENOENT) return 27;
    if (readlinkat(dir, "real/marker", buf, sizeof(buf)) != -1 || errno != EINVAL) return 13;
    if (renameat(dir, "jump", dir, "moved") || fstatat(dir, "moved", &st, AT_SYMLINK_NOFOLLOW) || st.st_ino != inode) return 14;
    DIR *stream = fdopendir(dup(dir));
    if (!stream) return 15;
    struct dirent *e;
    int seen = 0;
    while ((e = readdir(stream))) {
        if (!strcmp(e->d_name, "moved")) seen = e->d_type == DT_LNK && e->d_ino == inode;
    }
    if (closedir(stream) || !seen) return 16;
    if (unlinkat(dir, "moved", 0) || unlinkat(dir, "cycle", 0) || unlinkat(dir, "absolute", 0)
        || unlinkat(dir, "dangling", 0) || unlinkat(dir, "real/marker", 0)
        || unlinkat(dir, "real/deep", AT_REMOVEDIR) || unlinkat(dir, "real", AT_REMOVEDIR)
        || close(dir) || rmdir(root)) return 17;
    puts("relative and absolute links, metadata, directory entries and nofollow agree");
    return 0;
}

static const char self_exe[] = "/proc/self/exe";
static char vector_name[] = "exec-vector-child";

static int check_vectors(int argc, char **argv) {
    size_t bytes = 0;
    for (int vector = 0; vector < 2; ++vector) {
        char **entry = vector ? environ : argv + 2;
        for (; *entry; ++entry) {
            const unsigned char *p = (const unsigned char *)*entry;
            while (*p) {
                if (*p++ != 0xff) return 1;
                ++bytes;
            }
        }
    }
    return argc >= 2 && bytes == strtoul(argv[0], NULL, 10) ? 42 : 2;
}

static int try_exec(const char *path, char **argv, char **envp, int expected_errno) {
    pid_t pid = fork();
    if (pid < 0) return 1;
    if (pid == 0) {
        pid_t before = getpid();
        execve(path, argv, envp);
        int error = errno;
        _exit(expected_errno && error == expected_errno && getpid() == before ? 43 : 1);
    }
    int status;
    if (waitpid(pid, &status, 0) != pid || !WIFEXITED(status)) return 1;
    return WEXITSTATUS(status) != (expected_errno ? 43 : 42);
}

static int exec_limits(void) {
    enum { max_string = 32 * page, entries = 32 };
    char count[11], *args[entries + 3] = {count, vector_name}, *env[entries + 1] = {NULL};
    char *data = malloc(max_string + 1);
    if (!data) return 1;
    memset(data, 0xff, max_string);
    const int lengths[] = {4096, 4570, max_string - 1, max_string};
    for (size_t i = 0; i < sizeof(lengths) / sizeof(lengths[0]); ++i) {
        int len = lengths[i];
        data[len] = 0;
        snprintf(count, sizeof(count), "%010d", len);
        int error = len == max_string ? E2BIG : 0;
        args[2] = data;
        if (try_exec(self_exe, args, env, error)) return 2;
        args[2] = NULL;
        env[0] = data;
        if (try_exec(self_exe, args, env, error)) return 3;
        env[0] = NULL;
        data[len] = (char)0xff;
    }
    // The original filename, each terminating NUL, and one pointer per
    // argument/environment entry all occupy the same exec budget.
    struct rlimit stack;
    if (getrlimit(RLIMIT_STACK, &stack)) return 4;
    size_t limit = stack.rlim_cur / 4;
    if (limit > 6 << 20) limit = 6 << 20;
    if (limit < max_string) limit = max_string;
    size_t overhead = sizeof(self_exe) + sizeof(count) + sizeof(vector_name)
                    + (entries + 2) * sizeof(char *) + entries;
    size_t bytes = limit - overhead;
    size_t part = bytes / entries;
    size_t last = bytes - (entries-1) * part;
    char *tail = malloc(last + 2);
    if (!tail || part >= max_string || last + 1 >= max_string) return 5;
    memset(tail, 0xff, last + 1);
    data[part] = 0;
    for (int i = 0; i < entries/2; ++i) {
        args[2+i] = data;
        env[i] = data;
    }
    env[entries/2-1] = tail;
    for (unsigned extra = 0; extra <= 1; ++extra) {
        tail[last] = (char)0xff;
        tail[last + extra] = 0;
        snprintf(count, sizeof(count), "%010u", (unsigned)bytes + extra);
        if (try_exec(self_exe, args, env, extra ? E2BIG : 0)) return 6 + extra;
    }
    memset(data, 'p', page);
    data[page] = 0;
    if (try_exec(data, args, env, ENAMETOOLONG)) return 8;
    free(tail);
    free(data);
    puts("exec arguments and environment match single-string and shared stack limits");
    return 0;
}

static int supplementary_groups(void) {
    int count = getgroups(0, NULL);
    if (count < 0) return 1;
    gid_t *groups = calloc((size_t)count + 1, sizeof(*groups));
    if (!groups) return 2;
    groups[count] = (gid_t)-1;
    int read_count = getgroups(count + 1, groups);
    int intact = groups[count] == (gid_t)-1;
    free(groups);
    if (read_count != count || !intact) return 3;
    if (syscall(SYS_getgroups, -1, NULL) != -1 || errno != EINVAL) return 4;
    puts("supplementary groups queried and read; negative capacity rejected");
    return 0;
}

static void handled_wait_signal(int sig) {
    _exit(sig);
}

static int wait_signals(void) {
    const int signals[] = {SIGILL, SIGFPE};
    for (unsigned i = 0; i < sizeof(signals) / sizeof(signals[0]); i++) {
        int sig = signals[i];
        for (int mode = 0; mode < 4; mode++) {
            pid_t child = fork();
            if (child < 0) return 1;
            if (child == 0) {
                if (mode == 0) _exit(128 + sig);
                if (mode == 3) {
                    char command[96];
                    snprintf(command, sizeof(command), "/bin/busybox sh -c 'kill -%d $$'; rc=$?; exit $rc", sig);
                    close(STDERR_FILENO);
                    execl("/bin/busybox", "sh", "-c", command, (char *)NULL);
                    _exit(127);
                }
                if (signal(sig, mode == 1 ? SIG_DFL : handled_wait_signal) == SIG_ERR) _exit(1);
                raise(sig);
                _exit(2);
            }
            int status;
            if (wait4(child, &status, 0, NULL) != child) return 2;
            if (mode == 1) {
                if (!WIFSIGNALED(status) || WTERMSIG(status) != sig || WIFEXITED(status)) return 3;
                printf("signal=%d\n", WTERMSIG(status));
            } else {
                int expected = mode == 2 ? sig : 128 + sig;
                if (!WIFEXITED(status) || WEXITSTATUS(status) != expected || WIFSIGNALED(status)) return 4;
                printf("%s=%d wait=%04x\n", mode == 3 ? "shell" : "exited", WEXITSTATUS(status), status);
            }
        }
    }
    return 0;
}

int main(int argc, char **argv) {
    if (argc < 2) return 64;
    if (!strcmp(argv[1], vector_name)) return check_vectors(argc, argv);
    if (!strcmp(argv[1], "wait-signals")) return wait_signals();
    if (!strcmp(argv[1], "exec-limits")) return exec_limits();
    if (!strcmp(argv[1], "supplementary-groups")) return supplementary_groups();
    if (!strcmp(argv[1], "signal-stack")) return alternate_stack();
    if (!strcmp(argv[1], "posix-spawn")) return spawn_process();
    if (!strcmp(argv[1], "spawn-child")) return 23;
    if (!strcmp(argv[1], "directory-inodes")) return directory_inodes();
    if (!strcmp(argv[1], "file-symlinks")) return file_symlinks();
    if (!strcmp(argv[1], "entropy-devices")) return entropy_devices();
    if (!strcmp(argv[1], "large-map")) return large_map();
    if (!strcmp(argv[1], "stack-growth")) {
        struct rlimit lim;
        if (getrlimit(RLIMIT_STACK, &lim) || lim.rlim_cur < (8u << 20)) return 1;
        printf("stack checksum=%u\n", touch_stack(256));
        return 0;
    }
    if (!strcmp(argv[1], "discard")) return advice();
    if (!strcmp(argv[1], "yield")) {
        int rc = sched_yield();
        printf("sched_yield=%d\n", rc);
        return rc != 0;
    }
    if (!strcmp(argv[1], "regular-io") && argc == 3) return regular(argv[2]);
    if (!strcmp(argv[1], "atomic-writev")) return pipe_vectors();
    return 64;
}
