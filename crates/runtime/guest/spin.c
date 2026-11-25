// Spin for a second and a half without a system call, for MACWL_SAMPLE:
// only the sampler's kicks take the thread out of the guest.
#include <stdint.h>
#include <stdio.h>

static uint64_t counter(void) {
    uint64_t v;
    __asm__ volatile("isb; mrs %0, cntvct_el0" : "=r"(v));
    return v;
}

int main(void) {
    uint64_t freq;
    __asm__ volatile("mrs %0, cntfrq_el0" : "=r"(freq));
    uint64_t end = counter() + freq * 3 / 2;
    while (counter() < end)
        ;
    puts("spun");
    return 0;
}
