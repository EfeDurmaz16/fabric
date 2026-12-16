// Local Codex protocol fixture, following Fabric's scripts/fleet-docker/scripted-codex.sh.
// Use a real executable to exercise version probing and native cache eligibility.
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

static long long millis(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_REALTIME, &ts)) exit(8);
    return (long long)ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
}

int main(int argc, char **argv) {
    long long now = millis();
    if (argc < 2 || !getenv("HOME") || chdir(".") != 0) return 2;
    if (!strcmp(argv[1], "--version")) {
        char path[1024];
        snprintf(path, sizeof path, "%s/probes", getenv("HOME"));
        FILE *f = fopen(path, "a");
        if (!f) return 3;
        fprintf(f, "%lld\n", now);
        if (fclose(f)) return 4;
        puts("codex-cli 0.155.1");
        return 0;
    }
    if (!strcmp(argv[1], "login")) return 0;
    if (strcmp(argv[1], "exec") || argc < 4 || strcmp(argv[argc-2], "--")) return 5;
    FILE *input = fopen("input.txt", "r");
    char buf[100];
    if (!input || !fgets(buf, sizeof buf, input) || strcmp(buf, "fixture\n") || fclose(input)) return 6;
    printf("{\"type\":\"thread.started\",\"thread_id\":\"%s\"}\n",argv[argc-1]);
    puts("{\"type\":\"turn.started\"}");
    puts("{\"type\":\"item.started\",\"item\":{\"type\":\"command_execution\",\"command\":\"fixture\"}}");
    fflush(stdout);
    FILE *result = fopen("result.txt", "wx");
    if (!result) return 9;
    fprintf(result, "%s:%lld\n", argv[argc-1], now);
    if (fclose(result)) return 10;
    puts("{\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":0,\"cached_input_tokens\":0,\"output_tokens\":0}}");
    return 0;
}
