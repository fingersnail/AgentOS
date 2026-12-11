#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/file.h>
#include <sys/wait.h>
#include <unistd.h>

#define CHECK(test) do { if (!(test)) { dprintf(2, "lock check failed at %d errno=%d\n", __LINE__, errno); _exit(1); } } while (0)

static int set(int fd, int cmd, short type, off_t start, off_t len) {
    struct flock r = {.l_type=type, .l_whence=SEEK_SET, .l_start=start, .l_len=len};
    return fcntl(fd, cmd, &r);
}
static struct flock query(int fd, int cmd, short type, off_t start, off_t len) {
    struct flock r = {.l_type=type, .l_whence=SEEK_SET, .l_start=start, .l_len=len};
    CHECK(fcntl(fd, cmd, &r) == 0);
    return r;
}
static void send_byte(int fd, char c) { CHECK(write(fd, &c, 1) == 1); }
static char recv_byte(int fd) { char c; CHECK(read(fd, &c, 1) == 1); return c; }
static void joined(pid_t pid) {
    int status;
    CHECK(waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0);
}
static void handle(int sig) { (void)sig; }

static void posix(int fd, const char *path) {
    int a[2], b[2];
    int alias = open(path, O_RDWR);
    CHECK(alias >= 0 && pipe(a) == 0 && pipe(b) == 0);
    CHECK(set(fd,F_SETLK,F_WRLCK,0,30) == 0);
    CHECK(set(fd,F_SETLK,F_UNLCK,10,10) == 0);
    pid_t parent = getpid(), child = fork();
    CHECK(child >= 0);
    if (!child) {
        struct flock r = query(fd,F_GETLK,F_RDLCK,0,10);
        CHECK(r.l_type == F_WRLCK && r.l_pid == parent && r.l_start == 0 && r.l_len == 10);
        r = query(fd,F_GETLK,F_WRLCK,20,10);
        CHECK(r.l_start == 20 && r.l_len == 10);
        CHECK(query(fd,F_GETLK,F_WRLCK,10,10).l_type == F_UNLCK);
        CHECK(set(fd,F_SETLK,F_WRLCK,0,1) == -1 && errno == EAGAIN);
        send_byte(a[1],'s'); CHECK(recv_byte(b[0]) == 'm');
        r = query(fd,F_GETLK,F_WRLCK,15,1);
        CHECK(r.l_type == F_RDLCK && r.l_start == 0 && r.l_len == 30);
        CHECK(set(fd,F_SETLK,F_RDLCK,0,30) == 0);
        CHECK(set(fd,F_SETLK,F_WRLCK,0,30) == -1 && errno == EAGAIN);
        struct sigaction sa = {.sa_handler=handle};
        sigemptyset(&sa.sa_mask); CHECK(sigaction(SIGUSR1,&sa,NULL) == 0);
        send_byte(a[1],'i');
        CHECK(set(fd,F_SETLKW,F_WRLCK,0,30) == -1 && errno == EINTR);
        CHECK(signal(SIGUSR1,SIG_IGN) != SIG_ERR);
        send_byte(a[1],'w');
        CHECK(set(fd,F_SETLKW,F_WRLCK,0,30) == 0);
        send_byte(a[1],'g');
        _exit(0);
    }
    CHECK(recv_byte(a[0]) == 's');
    struct flock merged = {.l_type=F_RDLCK,.l_whence=SEEK_CUR,.l_start=0,.l_len=-30};
    CHECK(lseek(fd,30,SEEK_SET) == 30 && fcntl(fd,F_SETLK,&merged) == 0);
    send_byte(b[1],'m'); CHECK(recv_byte(a[0]) == 'i');
    struct pollfd notice = {.fd=a[0],.events=POLLIN};
    for (int i=0; poll(&notice,1,25) == 0; ++i) {
        CHECK(i < 100 && kill(child,SIGUSR1) == 0);
    }
    CHECK(recv_byte(a[0]) == 'w');
    CHECK(close(alias) == 0); // Closing another open of the same file releases process locks.
    CHECK(recv_byte(a[0]) == 'g');
    joined(child);
    CHECK(set(fd,F_SETLK,F_WRLCK,0,0) == 0); // The child's lock was released on exit.
    CHECK(set(fd,F_SETLK,F_UNLCK,0,0) == 0);
    close(a[0]); close(a[1]); close(b[0]); close(b[1]);
}

static void descriptions(int fd, const char *path) {
    int other = open(path,O_RDWR), copy = dup(fd);
    CHECK(other >= 0 && copy >= 0);
    CHECK(set(fd,F_OFD_SETLK,F_WRLCK,31,0) == 0);
    struct flock r = query(other,F_GETLK,F_WRLCK,32,1);
    CHECK(r.l_type == F_WRLCK && r.l_pid == -1 && r.l_len == 0);
    CHECK(query(copy,F_OFD_GETLK,F_WRLCK,32,1).l_type == F_UNLCK);
    CHECK(set(other,F_SETLK,F_RDLCK,31,0) == -1 && errno == EAGAIN);
    CHECK(flock(other,LOCK_EX|LOCK_NB) == 0);
    CHECK(flock(fd,LOCK_SH|LOCK_NB) == -1 && errno == EWOULDBLOCK);
    CHECK(flock(other,LOCK_UN) == 0);
    CHECK(flock(copy,LOCK_SH) == 0 && flock(other,LOCK_SH) == 0);
    CHECK(flock(copy,LOCK_EX|LOCK_NB) == -1 && errno == EWOULDBLOCK);
    CHECK(flock(other,LOCK_EX|LOCK_NB) == 0); // Failed conversion released copy's shared flock.
    int hold[2], done[2]; CHECK(pipe(hold) == 0 && pipe(done) == 0);
    pid_t child = fork(); CHECK(child >= 0);
    if (!child) {
        CHECK(close(fd) == 0 && close(copy) == 0);
        send_byte(done[1],'c'); CHECK(recv_byte(hold[0]) == 'u');
        CHECK(set(other,F_OFD_SETLKW,F_WRLCK,31,0) == 0);
        _exit(0);
    }
    CHECK(recv_byte(done[0]) == 'c' && close(fd) == 0);
    CHECK(set(other,F_OFD_SETLK,F_RDLCK,31,1) == -1 && errno == EAGAIN);
    send_byte(hold[1],'u'); CHECK(close(copy) == 0);
    joined(child); CHECK(close(other) == 0);
    close(hold[0]); close(hold[1]); close(done[0]); close(done[1]);
}

static void deadlock(int first, int second) {
    int a[2], b[2]; CHECK(pipe(a) == 0 && pipe(b) == 0);
    CHECK(set(first,F_SETLK,F_WRLCK,0,0) == 0);
    pid_t child=fork(); CHECK(child >= 0);
    if (!child) {
        CHECK(set(second,F_SETLK,F_WRLCK,0,0) == 0);
        send_byte(a[1],'r'); CHECK(recv_byte(b[0]) == 'r');
        int rc=set(first,F_SETLKW,F_WRLCK,0,0);
        CHECK(rc == 0 || errno == EDEADLK);
        send_byte(a[1],rc == 0 ? 'g' : 'd');
        _exit(0);
    }
    CHECK(recv_byte(a[0]) == 'r'); send_byte(b[1],'r');
    int rc=set(second,F_SETLKW,F_WRLCK,0,0);
    CHECK(rc == 0 || errno == EDEADLK);
    CHECK(set(first,F_SETLK,F_UNLCK,0,0) == 0);
    CHECK(recv_byte(a[0]) == (rc == 0 ? 'd' : 'g'));
    joined(child); close(a[0]); close(a[1]); close(b[0]); close(b[1]);
}

int main(void) {
    char one[]="/tmp/record-lock-a-XXXXXX", two[]="/tmp/record-lock-b-XXXXXX";
    int fd=mkstemp(one), other=mkstemp(two);
    CHECK(fd >= 0 && other >= 0);
    posix(fd,one); deadlock(fd,other); descriptions(fd,one);
    CHECK(close(other) == 0 && unlink(one) == 0 && unlink(two) == 0);
    puts("record and flock checks passed");
    return 0;
}
