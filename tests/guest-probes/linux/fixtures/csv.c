#define _GNU_SOURCE
#include <dirent.h>
#include <fcntl.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>
#include <errno.h>

static int root_contains(const char *name) {
    DIR *directory = opendir("/");
    if (!directory) return -1;
    int found = 0;
    struct dirent *entry;
    while ((entry = readdir(directory))) {
        if (!strcmp(entry->d_name, name)) found = 1;
    }
    closedir(directory);
    return found;
}

static int absent(const char *path) {
    struct stat st;
    struct statx sx;
    return syscall(SYS_stat, path, &st) == -1 && errno == ENOENT
        && lstat(path, &st) == -1 && errno == ENOENT
        && fstatat(AT_FDCWD, path, &st, 0) == -1 && errno == ENOENT
        && statx(AT_FDCWD, path, 0, STATX_BASIC_STATS, &sx) == -1 && errno == ENOENT
        && access(path, F_OK) == -1 && errno == ENOENT
        && open(path, O_RDONLY | O_DIRECTORY) == -1 && errno == ENOENT
        && chdir(path) == -1 && errno == ENOENT;
}

int main(int argc, char **argv) {
    if (argc != 2) return 2;
    FILE *in = fopen(argv[1], "r");
    if (!in) return 3;
    unsigned sum[2] = {0}, count[2] = {0};
    char line[80], key;
    unsigned value;
    while (fgets(line, sizeof line, in)) {
        if (sscanf(line, "%c,%u", &key, &value) != 2 || key < 'A' || key > 'B') return 4;
        sum[key - 'A'] += value;
        count[key - 'A']++;
    }
    fclose(in);
    FILE *late = fopen("/late", "r");
    if (!late || fgetc(late) != 'Y') return 5;
    fclose(late);
    if (fopen("/denied", "r") || errno != ENOENT) return 10;
    if (fopen("/missing-tree/sub/leaf", "r") || errno != ENOENT) return 12;
    if (root_contains("denied") != 0 || root_contains("missing-tree") != 0) return 13;
    if (!absent("/denied") || !absent("/missing-tree") || !absent("/missing-tree/sub")) return 14;
    if (root_contains("late") != 1 || root_contains("declared-on-demand") != 1) return 15;
    struct stat st;
    if (stat("/declared-on-demand", &st) || st.st_size != 1) return 16;
    if (syscall(10000) != -1 || errno != ENOSYS) return 11;
    char result[64];
    long n = syscall(0x41534f53, "clock", "[]", 2, result, sizeof result);
    if (n <= 0 || n >= sizeof result) return 6;
    result[n] = 0;
    if (!strstr(result, "U64")) return 7;
    FILE *out = fopen("/averages", "w");
    if (!out || !count[0] || !count[1]) return 8;
    for (int i=0; i<2; ++i) fprintf(out, "%c,%u\n", 'A'+i, sum[i]/count[i]);
    if (fclose(out)) return 9;
    puts("averages ready");
    return 0;
}
