#include <stdio.h>
#include <string.h>

int main(void) {
    FILE *input = fopen("/data/input.csv", "r");
    char row[96];
    unsigned sums[2] = {0}, counts[2] = {0};
    if (!input || !fgets(row, sizeof row, input) || strcmp(row, "category,value\n")) return 1;
    while (fgets(row, sizeof row, input)) {
        char category, extra;
        unsigned value;
        if (sscanf(row, "%c,%u %c", &category, &value, &extra) != 2) return 2;
        if (category != 'A' && category != 'B') return 3;
        unsigned index = category == 'A' ? 0 : 1;
        sums[index] += value;
        counts[index]++;
    }
    if (ferror(input) || fclose(input) || !counts[0] || !counts[1]) return 4;
    FILE *late = fopen("/data/ready.txt", "r");
    if (!late || !fgets(row, sizeof row, late) || strcmp(row, "ready\n") || fclose(late)) return 5;
    FILE *output = fopen("/data/means.csv", "w");
    if (!output) return 6;
    if (fprintf(output, "A,%u\nB,%u\n", sums[0] / counts[0], sums[1] / counts[1]) < 0 || fclose(output)) return 7;
    puts("means written");
    return 0;
}
