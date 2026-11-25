// The memory model litmus test (message passing): one thread stores
// data = i, then flag = i; another loads flag, then data. Under TSO (x86's
// model) stores and loads each stay in order, so data >= flag always; under
// Arm's weak model the reader can see the new flag with old data. Prints
// "<model> <violations> <rounds>": model is what PR_GET_MEM_MODEL says.
// `tso.c tso` asks for TSO first (the threads inherit it); `tso.c exec`
// asks, then execs itself plain (the model goes back to the default).
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/prctl.h>
#include <unistd.h>

#define PR_GET_MEM_MODEL 0x6d4d444c
#define PR_SET_MEM_MODEL 0x4d4d444c
#define PR_SET_MEM_MODEL_TSO 1

#define ROUNDS 20000000UL

static struct {
    _Alignas(128) volatile uint64_t data;
    _Alignas(128) volatile uint64_t flag;
    _Alignas(128) volatile int go;
} s;

static void *writer(void *arg) {
    (void)arg;
    while (!s.go) {}
    for (uint64_t i = 1; i <= ROUNDS; i++) {
        s.data = i;
        s.flag = i;
    }
    return NULL;
}

int main(int argc, char **argv) {
    if (argc > 1 && (!strcmp(argv[1], "tso") || !strcmp(argv[1], "exec"))) {
        if (prctl(PR_SET_MEM_MODEL, PR_SET_MEM_MODEL_TSO, 0, 0, 0) != 0) {
            perror("PR_SET_MEM_MODEL");
            return 2;
        }
        if (!strcmp(argv[1], "exec")) {
            execl("/proc/self/exe", argv[0], (char *)NULL);
            perror("exec");
            return 2;
        }
    }
    int model = prctl(PR_GET_MEM_MODEL, 0, 0, 0, 0);
    pthread_t w;
    pthread_create(&w, NULL, writer, NULL);
    unsigned long violations = 0, rounds = 0;
    s.go = 1;
    for (;;) {
        uint64_t f = s.flag;
        uint64_t d = s.data;
        violations += d < f;
        rounds++;
        if (f == ROUNDS)
            break;
    }
    pthread_join(w, NULL);
    printf("%s %lu %lu\n", model == 1 ? "tso" : model == 0 ? "default" : "error", violations, rounds);
    return 0;
}
