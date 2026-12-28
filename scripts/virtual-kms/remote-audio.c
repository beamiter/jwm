// Private amd64 guest only. One 20 ms test block at 24 kHz, signed 16-bit
// mono. Resynchronize on a unique first sample after startup or an underrun.
#include <stdint.h>
#include <stdio.h>
#include <string.h>

int main(int argc, char **argv) {
    enum { samples = 480 };
    int16_t block[samples] = {-3000};
    uint32_t state = 37;
    for (int i = 1; i < samples; i++) {
        state = state * 1664525u + 1013904223u;
        block[i] = (int)(state >> 20) - 2048;
    }
    if (argc == 2 && !strcmp(argv[1], "generate")) {
        for (int i = 0; i < 120 * 50; i++) {
            if (fwrite(block, sizeof block, 1, stdout) != 1) return 1;
        }
        return fflush(stdout) != 0;
    }
    if (argc != 2 || strcmp(argv[1], "measure")) return 2;
    int total = 0, matches = 0, silence = 0, index = 0, last = 0;
    int16_t sample;
    while (fread(&sample, sizeof sample, 1, stdin) == 1) {
        total++;
        silence = sample == 0 ? silence + 1 : 0;
        index = sample == block[index] ? index + 1 : (sample == block[0]);
        if (index == samples) {
            matches++;
            last = total;
            index = 0;
        }
    }
    if (ferror(stdin)) return 1;
    printf("{\"samples\":%d,\"exact_blocks\":%d,\"since_last_block\":%d,"
           "\"trailing_silence\":%d}\n", total, matches, total - last, silence);
    return 0;
}
