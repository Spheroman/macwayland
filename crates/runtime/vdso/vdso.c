// The vDSO every guest process gets (AT_SYSINFO_EHDR; crates/runtime/src/
// vdso.rs): Linux's arm64 vDSO interface, so the C library reads the time
// without a system call, which here is a trip out of the VM (~1 µs; a
// game's main thread asks ~90,000 times a second).
//
// CLOCK_MONOTONIC (and _RAW, _COARSE) is the counter EL0 reads, CNTVCT_EL0:
// the guest's counter is the host's (the VM's timer offset is 0), which
// the host's CLOCK_UPTIME_RAW counts, and the system call answers from.
// CLOCK_REALTIME and CLOCK_BOOTTIME are the counter plus an offset the
// runtime keeps current in the data page just below this image (vvar).
// Other clocks, and clock_getres, are the system call.
//
// Built by scripts/build-vdso.sh into vdso.so, which is checked in.
#include <stdint.h>

struct timespec64 {
    int64_t tv_sec;
    int64_t tv_nsec;
};

struct timeval64 {
    int64_t tv_sec;
    int64_t tv_usec;
};

// Must match `Vvar` in crates/runtime/src/vdso.rs.
struct vvar {
    // CLOCK_REALTIME - CLOCK_MONOTONIC, in ns.
    volatile int64_t realtime;
    // CLOCK_BOOTTIME - CLOCK_MONOTONIC (the time the host slept), in ns.
    volatile int64_t boottime;
};

extern const struct vvar _vvar __attribute__((visibility("hidden")));

#define NSEC 1000000000LL

static inline uint64_t counter(void) {
    uint64_t v;
    // The ISB keeps the read from being taken early, as Linux's does.
    __asm__ volatile("isb; mrs %0, cntvct_el0" : "=r"(v)::"memory");
    return v;
}

static inline uint64_t frequency(void) {
    uint64_t v;
    __asm__ volatile("mrs %0, cntfrq_el0" : "=r"(v));
    return v;
}

// The counter in ns, rounded down as the host's conversion is.
static inline int64_t monotonic(void) {
    uint64_t c = counter(), f = frequency();
    return (int64_t)((c / f) * NSEC + (c % f) * NSEC / f);
}

static inline long syscall2(long nr, long a, long b) {
    register long x8 __asm__("x8") = nr;
    register long x0 __asm__("x0") = a;
    register long x1 __asm__("x1") = b;
    __asm__ volatile("svc #0" : "+r"(x0) : "r"(x8), "r"(x1) : "memory");
    return x0;
}

#define SYS_gettimeofday 169
#define SYS_clock_gettime 113
#define SYS_clock_getres 114

int __kernel_clock_gettime(int clock, struct timespec64 *ts) {
    int64_t ns;
    switch (clock) {
    case 1: // CLOCK_MONOTONIC
    case 4: // CLOCK_MONOTONIC_RAW
    case 6: // CLOCK_MONOTONIC_COARSE
        ns = monotonic();
        break;
    case 0: // CLOCK_REALTIME
    case 5: // CLOCK_REALTIME_COARSE
        ns = monotonic() + _vvar.realtime;
        break;
    case 7: // CLOCK_BOOTTIME
        ns = monotonic() + _vvar.boottime;
        break;
    default:
        return syscall2(SYS_clock_gettime, clock, (long)ts);
    }
    ts->tv_sec = ns / NSEC;
    ts->tv_nsec = ns % NSEC;
    return 0;
}

int __kernel_gettimeofday(struct timeval64 *tv, void *tz) {
    if (tz) return syscall2(SYS_gettimeofday, (long)tv, (long)tz);
    if (tv) {
        int64_t ns = monotonic() + _vvar.realtime;
        tv->tv_sec = ns / NSEC;
        tv->tv_usec = ns % NSEC / 1000;
    }
    return 0;
}

int __kernel_clock_getres(int clock, struct timespec64 *res) {
    return syscall2(SYS_clock_getres, clock, (long)res);
}

// Where a signal handler returns to when it has no SA_RESTORER, as on
// Linux (the runtime has its own; unwinders know this sequence).
__asm__(".globl __kernel_rt_sigreturn\n"
        ".type __kernel_rt_sigreturn, %function\n"
        "__kernel_rt_sigreturn:\n"
        "  mov x8, #139\n"
        "  svc #0\n"
        ".size __kernel_rt_sigreturn, .-__kernel_rt_sigreturn\n");
