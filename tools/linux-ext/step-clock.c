/* Mark the beginning of a fresh interpreter's exec on the same monotonic clock as Python. */
#include <stdio.h>
#include <stdlib.h>
#include <time.h>
#include <unistd.h>

int main(int argc, char **argv)
{
    struct timespec now;
    char value[32];
    if (argc < 2 || clock_gettime(CLOCK_MONOTONIC, &now))
        return 1;
    snprintf(value, sizeof(value), "%lld", (long long)now.tv_sec * 1000000000 + now.tv_nsec);
    if (setenv("M7_TOOL_START_NS", value, 1))
        return 1;
    execvp(argv[1], argv + 1);
    perror("execvp");
    return 127;
}
