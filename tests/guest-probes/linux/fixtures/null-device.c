#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <sys/uio.h>
#include <unistd.h>

#define CHECK(x) do { if (!(x)) { fprintf(stderr, "null line %d errno %d\n", __LINE__, errno); return 1; } } while (0)
static char buffer[196619];

int main(int argc, char **argv) {
    const char *path = "/dev/null";
    struct stat st; struct statx sx;
    if (argc == 2 && !strcmp(argv[1], "user")) {
        int fd = open(path, O_RDONLY);
        CHECK(fd >= 0 && fstat(fd, &st) == 0 && S_ISREG(st.st_mode));
        CHECK(read(fd, buffer, 1) == 1 && buffer[0] == 'u' && close(fd) == 0);
        return 0;
    }
    if (argc == 2 && !strcmp(argv[1], "inherited")) {
        CHECK(stat(path, &st) == 0 && S_ISCHR(st.st_mode));
    }
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    CHECK(fd >= 0 && write(fd, buffer, sizeof(buffer)) == sizeof(buffer));
    struct iovec iov[] = { {buffer, 11}, {buffer, sizeof(buffer)} };
    CHECK(writev(fd, iov, 2) == (ssize_t)sizeof(buffer) + 11);
    CHECK(read(fd, buffer, 1) < 0 && errno == EBADF);
    CHECK(pwrite(fd, buffer, sizeof(buffer), 37) == sizeof(buffer));
    CHECK(readv(fd, iov, 0) < 0 && errno == EBADF);
    CHECK(fstat(fd, &st) == 0 && S_ISCHR(st.st_mode) && (st.st_mode & 0777) == 0666);
    CHECK(major(st.st_rdev) == 1 && minor(st.st_rdev) == 3 && close(fd) == 0);
    fd = open(path, O_RDWR | O_APPEND);
    CHECK(fd >= 0 && read(fd, buffer, sizeof(buffer)) == 0 && lseek(fd, 1729, SEEK_SET) == 0);
    int copy = dup(fd);
    CHECK(copy >= 0 && pread(copy, buffer, sizeof(buffer), 97) == 0);
    CHECK(readv(copy, iov, 2) == 0 && close(copy) == 0);
    CHECK(stat(path, &st) == 0 && S_ISCHR(st.st_mode) && st.st_size == 0);
    CHECK(statx(AT_FDCWD, path, 0, STATX_BASIC_STATS, &sx) == 0 && S_ISCHR(sx.stx_mode));
    CHECK(sx.stx_rdev_major == 1 && sx.stx_rdev_minor == 3 && close(fd) == 0);
    puts("null character device, EOF, discarded writes, seek and statx ok");
    return 0;
}
