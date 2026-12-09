// The guest's clocks: what a clock_gettime costs, and whether the counter
// EL0 reads (CNTVCT_EL0, which Wine and a vDSO read directly) agrees with
// CLOCK_MONOTONIC on every CPU a thread runs on.
//
// THREADS threads each, many times: read the counter, clock_gettime
// (CLOCK_MONOTONIC), the counter again, and take how far the clock is
// from the counter's time (ns); a thread moved between CPUs whose counters
// differ sees the difference jump. Samples whose bracket is over 20 µs
// (the thread was preempted) bound nothing and are skipped. Prints "clock_gettime N ns; counter -
// monotonic: min A ns, max B ns".
#define _GNU_SOURCE
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <time.h>

static inline uint64_t cntvct(void) {
    uint64_t v;
    __asm__ volatile("isb; mrs %0, cntvct_el0" : "=r"(v));
    return v;
}

static inline uint64_t cntfrq(void) {
    uint64_t v;
    __asm__ volatile("mrs %0, cntfrq_el0" : "=r"(v));
    return v;
}

static long long lo = (1LL << 62), hi = -(1LL << 62);
static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;

static void *probe(void *arg) {
    (void)arg;
    uint64_t f = cntfrq();
    long long mn = (1LL << 62), mx = -(1LL << 62);
    for (int i = 0; i < 20000; i++) {
        uint64_t a = cntvct();
        struct timespec t;
        clock_gettime(CLOCK_MONOTONIC, &t);
        uint64_t b = cntvct();
        if ((b - a) * 1000000000u / f > 20000) continue; // preempted: no bound
        unsigned __int128 mid = (unsigned __int128)((a + b) / 2) * 1000000000u / f;
        long long d = (long long)t.tv_sec * 1000000000LL + t.tv_nsec - (long long)mid;
        if (d < mn) mn = d;
        if (d > mx) mx = d;
        if (i % 1000 == 0) sched_yield();
    }
    pthread_mutex_lock(&lock);
    if (mn < lo) lo = mn;
    if (mx > hi) hi = mx;
    pthread_mutex_unlock(&lock);
    return 0;
}

int main(int argc, char **argv) {
    int n = argc > 1 ? atoi(argv[1]) : 8;
    struct timespec t0, t1, t;
    clock_gettime(CLOCK_MONOTONIC, &t0);
    for (int i = 0; i < 100000; i++) clock_gettime(CLOCK_MONOTONIC, &t);
    clock_gettime(CLOCK_MONOTONIC, &t1);
    double each = ((t1.tv_sec - t0.tv_sec) * 1e9 + (t1.tv_nsec - t0.tv_nsec)) / 100000;
    pthread_t ts[64];
    if (n > 64) n = 64;
    for (int i = 0; i < n; i++) pthread_create(&ts[i], 0, probe, 0);
    for (int i = 0; i < n; i++) pthread_join(ts[i], 0);
    printf("clock_gettime %.0f ns; counter - monotonic: min %lld ns, max %lld ns\n", each, lo, hi);
    return 0;
}
