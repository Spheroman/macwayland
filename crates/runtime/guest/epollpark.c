// Many epoll waits that park: THREADS threads each wait on an epoll set of
// their own (a pipe in it, which a thread of its own writes a byte to about
// every millisecond) with a 1 ms timeout, over and over, while spinning
// threads keep every CPU wanted, so the waits park rather than sleep in the
// host, and end by the timeout or the byte, whichever comes first. On
// macOS, closing a parked wait's dup of the set's kqueue while a waiter
// thread of the host took its event marked the kqueue as closing, for good:
// every later epoll_wait on the set said EBADF.
//
//   epollpark [THREADS [SPINNERS [SECONDS]]]
//
// Prints "waits N, errors E" (epoll_waits that failed, other than EINTR).
#include <errno.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/epoll.h>
#include <unistd.h>

static volatile int stop;
static long waits, errors;

static void *writer(void *a) {
    int fd = (int)(long)a;
    while (!stop) {
        write(fd, "x", 1);
        usleep(1000);
    }
    return 0;
}

static void *waiter(void *a) {
    (void)a;
    int ep = epoll_create1(0), p[2];
    if (ep < 0 || pipe(p)) return 0;
    struct epoll_event ev = {.events = EPOLLIN}, out;
    epoll_ctl(ep, EPOLL_CTL_ADD, p[0], &ev);
    pthread_t t;
    pthread_create(&t, 0, writer, (void *)(long)p[1]);
    char buf[64];
    while (!stop) {
        int n = epoll_wait(ep, &out, 1, 1);
        if (n < 0 && errno != EINTR) {
            if (__atomic_fetch_add(&errors, 1, __ATOMIC_RELAXED) == 0) perror("epoll_wait");
            usleep(1000);
        } else if (n > 0) {
            read(p[0], buf, sizeof buf);
        }
        __atomic_fetch_add(&waits, 1, __ATOMIC_RELAXED);
    }
    return 0;
}

static void *spinner(void *a) {
    (void)a;
    while (!stop) __asm__ volatile("" ::: "memory");
    return 0;
}

int main(int argc, char **argv) {
    int threads = argc > 1 ? atoi(argv[1]) : 64;
    int spinners = argc > 2 ? atoi(argv[2]) : 32;
    int seconds = argc > 3 ? atoi(argv[3]) : 20;
    pthread_t t;
    for (int i = 0; i < spinners; i++) pthread_create(&t, 0, spinner, 0);
    for (int i = 0; i < threads; i++) pthread_create(&t, 0, waiter, 0);
    sleep(seconds);
    stop = 1;
    usleep(100000);
    printf("waits %ld, errors %ld\n", waits, errors);
    return 0;
}
