#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pty.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <unistd.h>

#define CHECK(test) do { if (!(test)) { fprintf(stderr, "rights line %d errno %d\n", __LINE__, errno); return 1; } } while (0)

static ssize_t send_fds(int socket, const int *fds, size_t count, int type) {
    struct iovec iov[] = { { "ab", 2 }, { "cdef", 4 } };
    union { struct cmsghdr align; char buf[CMSG_SPACE(4 * sizeof(int))]; } control = {0};
    struct msghdr msg = { .msg_iov = iov, .msg_iovlen = 2,
                          .msg_control = control.buf, .msg_controllen = CMSG_SPACE(count * sizeof(int)) };
    struct cmsghdr *c = CMSG_FIRSTHDR(&msg);
    c->cmsg_level = SOL_SOCKET;
    c->cmsg_type = type;
    c->cmsg_len = CMSG_LEN(count * sizeof(int));
    memcpy(CMSG_DATA(c), fds, count * sizeof(int));
    return sendmsg(socket, &msg, MSG_NOSIGNAL);
}

struct packet {
    char data[24];
    int fds[4], flags;
    size_t count, space;
};

static ssize_t receive(int socket, struct packet *p, size_t bytes, size_t room, int flags) {
    union { struct cmsghdr align; char buf[CMSG_SPACE(4 * sizeof(int))]; } control = {0};
    struct iovec iov[] = { { p->data, 1 }, { p->data + 1, bytes - 1 } };
    struct msghdr msg = { .msg_iov = iov, .msg_iovlen = 2,
                          .msg_control = room ? control.buf : NULL, .msg_controllen = room };
    ssize_t n = recvmsg(socket, &msg, flags);
    if (n < 0) return n;
    p->flags = msg.msg_flags;
    p->space = msg.msg_controllen;
    p->count = 0;
    struct cmsghdr *c = CMSG_FIRSTHDR(&msg);
    if (c) {
        if (c->cmsg_type != SCM_RIGHTS || c->cmsg_level != SOL_SOCKET || c->cmsg_len < CMSG_LEN(0)) return -1;
        p->count = (c->cmsg_len - CMSG_LEN(0)) / sizeof(int);
        if (p->count > 4) return -1;
        memcpy(p->fds, CMSG_DATA(c), p->count * sizeof(int));
    }
    return n;
}

static int terminal_rights(void) {
    int sockets[2], fds[2]; char name[64], data[32]; struct packet p;
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, sockets) == 0);
    CHECK(openpty(&fds[0], &fds[1], name, NULL, NULL) == 0);
    CHECK(write(sockets[0], "x", 1) == 1);
    CHECK(send_fds(sockets[0], fds, 2, SCM_RIGHTS) == 6);
    CHECK(write(sockets[0], "z", 1) == 1);
    CHECK(close(fds[0]) == 0 && close(fds[1]) == 0);
    CHECK(receive(sockets[1], &p, 3, CMSG_SPACE(2*sizeof(int)), MSG_CMSG_CLOEXEC) == 3);
    CHECK(p.count == 2 && !(p.flags & MSG_CTRUNC) && !memcmp(p.data, "xab", 3));
    CHECK((fcntl(p.fds[0], F_GETFD) & FD_CLOEXEC) && (fcntl(p.fds[1], F_GETFD) & FD_CLOEXEC));
    CHECK(write(p.fds[0], "peer\n", 5) == 5 && read(p.fds[1], data, sizeof(data)) == 5 && !memcmp(data, "peer\n", 5));
    CHECK(close(p.fds[0]) == 0 && close(p.fds[1]) == 0 && access(name, F_OK) < 0 && errno == ENOENT);
    CHECK(receive(sockets[1], &p, 20, CMSG_SPACE(sizeof(int)), 0) == 5);
    CHECK(p.count == 0 && p.space == 0 && !memcmp(p.data, "cdefz", 5));
    CHECK(receive(sockets[1], &p, 1, 0, MSG_DONTWAIT) < 0 && errno == EAGAIN);
    CHECK(close(sockets[0]) == 0 && close(sockets[1]) == 0);
    return 0;
}

static int partial_control(void) {
    int s[2], nested[2]; struct packet p; char tmp[] = "/tmp/rights-XXXXXX", byte;
    int file = mkstemp(tmp);
    CHECK(file >= 0 && unlink(tmp) == 0 && write(file, "123", 3) == 3 && lseek(file, 0, SEEK_SET) == 0);
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, s) == 0 && socketpair(AF_UNIX, SOCK_STREAM, 0, nested) == 0);
    int fds[] = {file, file, nested[0]};
    CHECK(send_fds(s[0], fds, 3, SCM_RIGHTS) == 6 && write(s[0], "after", 5) == 5);
    CHECK(receive(s[1], &p, 20, CMSG_LEN(sizeof(int)), 0) == 6);
    CHECK(!memcmp(p.data, "abcdef", 6) && (p.flags & MSG_CTRUNC) && p.count == 1);
    CHECK(p.space == CMSG_LEN(sizeof(int)) && fcntl(p.fds[0], F_GETFD) == 0);
    CHECK(read(p.fds[0], &byte, 1) == 1 && byte == '1' && read(file, &byte, 1) == 1 && byte == '2');
    CHECK(close(p.fds[0]) == 0 && recv(s[1], p.data, 5, 0) == 5 && !memcmp(p.data, "after", 5));
    CHECK(send_fds(s[0], nested, 1, SCM_RIGHTS) == 6 && close(nested[0]) == 0);
    CHECK(receive(s[1], &p, 20, CMSG_SPACE(sizeof(int)), 0) == 6 && p.count == 1);
    CHECK(write(nested[1], "N", 1) == 1 && read(p.fds[0], &byte, 1) == 1 && byte == 'N');
    CHECK(close(p.fds[0]) == 0 && close(nested[1]) == 0);
    CHECK(send_fds(s[0], &file, 1, 0x1357) < 0 && errno == EINVAL);
    CHECK(send_fds(s[0], &file, 1, SCM_RIGHTS) == 6);
    CHECK(receive(s[1], &p, 10, 0, 0) == 6 && !p.count && (p.flags & MSG_CTRUNC));
    CHECK(close(s[1]) == 0 && send_fds(s[0], &file, 1, SCM_RIGHTS) < 0 && errno == EPIPE);
    CHECK(close(s[0]) == 0 && close(file) == 0);
    return 0;
}

static int release_unread(void) {
    for (int discard = 0; discard < 2; discard++) {
        int s[2], master, slave; char name[64], byte;
        CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, s) == 0 && openpty(&master, &slave, name, NULL, NULL) == 0);
        CHECK(send_fds(s[0], &master, 1, SCM_RIGHTS) == 6 && close(master) == 0 && access(name, F_OK) == 0);
        if (discard) CHECK(read(s[1], &byte, 1) == 1 && byte == 'a');
        CHECK(close(s[1]) == 0 && access(name, F_OK) < 0 && errno == ENOENT);
        CHECK(read(slave, &byte, 1) == 0 && close(slave) == 0 && close(s[0]) == 0);
    }
    return 0;
}

int main(void) {
    CHECK(terminal_rights() == 0 && partial_control() == 0 && release_unread() == 0);
    puts("SCM_RIGHTS stream payload, shared file offset, PTY, truncation, CLOEXEC and close ok");
    return 0;
}
