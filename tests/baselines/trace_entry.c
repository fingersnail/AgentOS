#define _POSIX_C_SOURCE 200809L
#include <errno.h>
#include <fcntl.h>
#include <inttypes.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/resource.h>
#include <time.h>
#include <unistd.h>

static int parse_limit(const char *value, rlim_t *out)
{
    if (strcmp(value, "-1") == 0) {
        *out = RLIM_INFINITY;
        return 0;
    }
    char *end;
    errno = 0;
    uintmax_t limit = strtoumax(value, &end, 10);
    if (*value < '0' || *value > '9' || *end || errno || (rlim_t)limit != limit) {
        errno = EINVAL;
        return -1;
    }
    *out = (rlim_t)limit;
    return 0;
}

static int apply_lane_limit(void)
{
    const char *value = getenv("Q1_LANE_NOFILE");
    if (!value)
        return 0;
    char *limits = strdup(value);
    if (!limits)
        return -1;
    char *hard = strchr(limits, ':');
    if (hard)
        *hard++ = '\0';
    struct rlimit limit;
    int rc = getrlimit(RLIMIT_NOFILE, &limit);
    if (rc == 0)
        rc = parse_limit(limits, &limit.rlim_cur);
    if (rc == 0 && hard && *hard)
        rc = parse_limit(hard, &limit.rlim_max);
    if (rc == 0)
        rc = setrlimit(RLIMIT_NOFILE, &limit);
    free(limits);
    return rc == 0 ? unsetenv("Q1_LANE_NOFILE") : rc;
}

int main(int argc, char **argv)
{
    if (argc < 3) {
        fputs("usage: trace-entry OUTPUT PROGRAM [ARGS...]\n", stderr);
        return 2;
    }
    if (apply_lane_limit() < 0) {
        perror("Q1_LANE_NOFILE");
        return 1;
    }
    int output = open(argv[1], O_WRONLY | O_CREAT | O_EXCL | O_CLOEXEC, 0666);
    struct timespec now;
    if (output < 0 || clock_gettime(CLOCK_MONOTONIC, &now) < 0) {
        perror("trace-entry");
        return 1;
    }
    // The parent reads one timestamp. Replacing fd 1 closes the handshake
    // before exec, so descendants write directly to the turn's output file.
    int64_t ns = (int64_t)now.tv_sec * 1000000000 + now.tv_nsec;
    if (dprintf(STDOUT_FILENO, "%" PRId64 "\n", ns) < 0 || dup2(output, STDOUT_FILENO) < 0) {
        perror("trace-entry stdout");
        return 1;
    }
    close(output);
    execvp(argv[2], &argv[2]);
    perror(argv[2]);
    return 1;
}
