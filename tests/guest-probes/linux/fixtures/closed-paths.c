#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <spawn.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

extern char **environ;
static const char shared[] = "/q533-shared";
static const char declared[] = "/q533-demand";

static int absent(const char *path) {
    struct stat info;
    return openat(AT_FDCWD, path, O_RDONLY) == -1 && errno == ENOENT
        && fstatat(AT_FDCWD, path, &info, 0) == -1 && errno == ENOENT;
}

static int child_status(pid_t child) {
    int status;
    if (child < 0 || waitpid(child, &status, 0) != child || !WIFEXITED(status))
        return 20;
    return WEXITSTATUS(status);
}

int main(int argc, char **argv) {
    if (argc != 2)
        return 2;
    if (!strcmp(argv[1], "grandchild")) {
        struct stat info;
        return !(absent(shared) && absent("/q533-grandchild")
            && stat(declared, &info) == 0 && info.st_size == 1);
    }
    pid_t child = fork();
    if (child != 0)
        return child_status(child);
    if (!strcmp(argv[1], "open")) {
        char value;
        int fd = openat(AT_FDCWD, shared, O_RDONLY);
        _exit(!(fd >= 0 && read(fd, &value, 1) == 1 && value == 'Y'));
    }
    if (strcmp(argv[1], "closed") || !absent(shared) || !absent("/q533-child"))
        _exit(3);
    char *args[] = { "/q533-program", "grandchild", 0 };
    pid_t grandchild;
    if (posix_spawn(&grandchild, args[0], 0, 0, args, environ))
        _exit(4);
    _exit(child_status(grandchild));
}
