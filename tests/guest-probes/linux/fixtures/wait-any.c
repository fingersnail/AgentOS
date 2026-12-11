#include <fcntl.h>
#include <sys/wait.h>
#include <unistd.h>

/* The scenario releases the second open after both children and their parent
   are blocked. Only that child may satisfy the parent's first wait. */
int main(void) {
    pid_t first = fork();
    if (first < 0) return 1;
    if (first == 0) {
        open("/wait-first", O_RDONLY);
        _exit(3);
    }
    pid_t second = fork();
    if (second < 0) return 2;
    if (second == 0) {
        open("/wait-second", O_RDONLY);
        _exit(7);
    }
    int status;
    if (waitpid(-1, &status, 0) != second) return 3;
    if (!WIFEXITED(status) || WEXITSTATUS(status) != 7) return 4;
    return write(STDOUT_FILENO, "second=7\n", 9) == 9 ? 0 : 5;
}
