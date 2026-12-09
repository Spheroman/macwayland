// A job system's fan-out, as a game engine's main thread runs one: the main
// thread posts a batch of JOBS small jobs (WORK microseconds each) and wakes
// WORKERS threads waiting on one futex word; they take jobs until none are
// left, and the last to finish wakes the main thread, which then posts the
// next batch. For SECONDS.
//
//   fanout [WORKERS [JOBS [WORK [SECONDS]]]]
//
// Every wait and wake goes through the same futex (one bucket of the
// runtime's futex table): what Deadlock's 17 job threads do ~2,700 times a
// second each. Prints "workers W jobs J work U: N batches/s".
#define _GNU_SOURCE
#include <linux/futex.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

static _Alignas(64) atomic_uint batch;   // bumped to post a batch; workers wait on it
static _Alignas(64) atomic_int left;     // jobs not yet taken
static _Alignas(64) atomic_int pending;  // jobs not yet finished
static _Alignas(64) atomic_uint done;    // bumped when a batch is finished; main waits on it
static atomic_int stop;
static int work_us = 5;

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

static void futex_wait(atomic_uint *w, unsigned v) {
    syscall(SYS_futex, w, FUTEX_WAIT_PRIVATE, v, 0, 0, 0);
}

static void futex_wake(atomic_uint *w, int n) {
    syscall(SYS_futex, w, FUTEX_WAKE_PRIVATE, n, 0, 0, 0);
}

static void *worker(void *unused) {
    (void)unused;
    unsigned seen = 0;
    while (!atomic_load(&stop)) {
        unsigned b = atomic_load(&batch);
        if (b == seen) {
            futex_wait(&batch, b);
            continue;
        }
        seen = b;
        while (atomic_fetch_sub(&left, 1) > 0) {
            spin(work_us);
            if (atomic_fetch_sub(&pending, 1) == 1) {
                atomic_fetch_add(&done, 1);
                futex_wake(&done, 1);
            }
        }
    }
    return 0;
}

int main(int argc, char **argv) {
    int workers = argc > 1 ? atoi(argv[1]) : 17;
    int jobs = argc > 2 ? atoi(argv[2]) : 34;
    work_us = argc > 3 ? atoi(argv[3]) : 5;
    double seconds = argc > 4 ? atof(argv[4]) : 3;
    pthread_t *t = calloc(workers, sizeof *t);
    for (int i = 0; i < workers; i++) pthread_create(&t[i], 0, worker, 0);
    long batches = 0;
    double start = now(), end = start + seconds;
    while (now() < end) {
        unsigned d = atomic_load(&done);
        atomic_store(&pending, jobs);
        atomic_store(&left, jobs);
        atomic_fetch_add(&batch, 1);
        futex_wake(&batch, workers);
        while (atomic_load(&done) == d) futex_wait(&done, d);
        batches++;
    }
    double took = now() - start;
    atomic_store(&stop, 1);
    atomic_fetch_add(&batch, 1);
    futex_wake(&batch, workers);
    for (int i = 0; i < workers; i++) pthread_join(t[i], 0);
    printf("workers %d jobs %d work %d: %.0f batches/s\n", workers, jobs, work_us, batches / took);
    return 0;
}
