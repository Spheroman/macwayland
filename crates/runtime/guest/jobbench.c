// Many threads waking each other, as a game engine's job threads do:
// PAIRS pairs of threads hand a token back and forth through a futex word,
// each doing WORK microseconds of work (a spin) with it, for SECONDS.
//
//   jobbench [PAIRS [WORK [SECONDS]]]
//
// With more threads than CPUs, a wait leaves its CPU to another task
// (parks), so this is the scheduler's throughput: tasks queued and taken as
// they wake. Prints "pairs P work W: N round trips/s".
#define _GNU_SOURCE
#include <linux/futex.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

static atomic_int stop;
static int work_us = 2;

struct pair {
    _Alignas(64) atomic_uint turn; // whose turn: 0 or 1
    long rounds;
};

static double now(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec + t.tv_nsec * 1e-9;
}

static void spin(int us) {
    double end = now() + us * 1e-6;
    while (now() < end) {
    }
}

static void wait_turn(struct pair *p, unsigned me) {
    unsigned t;
    while ((t = atomic_load(&p->turn)) != me && !atomic_load(&stop))
        syscall(SYS_futex, &p->turn, FUTEX_WAIT_PRIVATE, t, 0, 0, 0);
}

struct arg {
    struct pair *p;
    unsigned me;
};

static void *party(void *a) {
    struct arg *arg = a;
    struct pair *p = arg->p;
    while (!atomic_load(&stop)) {
        wait_turn(p, arg->me);
        if (atomic_load(&stop)) break;
        spin(work_us);
        if (arg->me == 0) p->rounds++;
        atomic_store(&p->turn, 1 - arg->me);
        syscall(SYS_futex, &p->turn, FUTEX_WAKE_PRIVATE, 1, 0, 0, 0);
    }
    return 0;
}

int main(int argc, char **argv) {
    int pairs = argc > 1 ? atoi(argv[1]) : 32;
    work_us = argc > 2 ? atoi(argv[2]) : 2;
    int seconds = argc > 3 ? atoi(argv[3]) : 5;
    struct pair *ps = aligned_alloc(64, sizeof(struct pair) * pairs);
    struct arg *args = calloc(pairs * 2, sizeof(struct arg));
    pthread_t *ts = calloc(pairs * 2, sizeof(pthread_t));
    for (int i = 0; i < pairs; i++) {
        atomic_init(&ps[i].turn, 0);
        ps[i].rounds = 0;
        for (unsigned m = 0; m < 2; m++) {
            args[2 * i + m] = (struct arg){&ps[i], m};
            pthread_create(&ts[2 * i + m], 0, party, &args[2 * i + m]);
        }
    }
    double t0 = now();
    sleep(seconds);
    atomic_store(&stop, 1);
    double t = now() - t0;
    long total = 0;
    for (int i = 0; i < pairs; i++) {
        total += ps[i].rounds;
        atomic_store(&ps[i].turn, 2);
        syscall(SYS_futex, &ps[i].turn, FUTEX_WAKE_PRIVATE, 2, 0, 0, 0);
    }
    for (int i = 0; i < pairs * 2; i++) pthread_join(ts[i], 0);
    printf("pairs %d work %d: %.0f round trips/s\n", pairs, work_us, total / t);
    return 0;
}
