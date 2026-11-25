// poll on a regular file at its end says it's readable, as Linux's always
// does, also when the CPU is wanted elsewhere (busy threads, more than the
// CPUs: the wait would park, its files watched by a kqueue, which says a
// file is readable only before its end). pressure-vessel's glib polled its
// mtree file so, and hung there.
#define _GNU_SOURCE
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>

static void *busy(void *arg) {
    (void)arg;
    for (;;)
        for (volatile int k = 0; k < 100000; k++)
            ;
    return 0;
}

static void hung(int sig) {
    (void)sig;
    static const char m[] = "hung\n";
    write(1, m, sizeof m - 1);
    _exit(1);
}

int main(int argc, char **argv) {
    int nbusy = argc > 1 ? atoi(argv[1]) : 4;
    signal(SIGALRM, hung);
    pthread_t b;
    for (int i = 0; i < nbusy; i++)
        pthread_create(&b, 0, busy, 0);
    int fd = open("/proc/self/exe", O_RDONLY);
    char buf[65536];
    while (read(fd, buf, sizeof buf) > 0)
        ;
    for (int i = 0; i < 200; i++) {
        alarm(5);
        struct pollfd p = { fd, POLLIN, 0 };
        int n = ppoll(&p, 1, NULL, NULL);
        if (n != 1 || !(p.revents & POLLIN)) {
            printf("ppoll %d, revents %#x\n", n, p.revents);
            return 1;
        }
    }
    puts("pollfile ok");
    return 0;
}
