// Unix stream socket throughput between two processes (an X client sending
// an image to the X server): 64 MiB in 64 KiB writes. Prints MB/s and the
// buffer sizes the socket reports.
#include <stdio.h>
#include <stdlib.h>
#include <sys/epoll.h>
#include <sys/socket.h>
#include <fcntl.h>
#include <errno.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

int main(void) {
    int sv[2];
    if (socketpair(AF_UNIX, SOCK_STREAM, 0, sv)) return 1;
    int snd = 0, rcv = 0;
    socklen_t l = sizeof snd;
    getsockopt(sv[0], SOL_SOCKET, SO_SNDBUF, &snd, &l);
    l = sizeof rcv;
    getsockopt(sv[1], SOL_SOCKET, SO_RCVBUF, &rcv, &l);
    static char buf[65536];
    const long total = 64L << 20;
    struct timespec a, b;
    clock_gettime(CLOCK_MONOTONIC, &a);
    if (fork() == 0) {
        close(sv[1]);
        for (long done = 0; done < total;) {
            ssize_t n = write(sv[0], buf, sizeof buf);
            if (n <= 0) _exit(1);
            done += n;
        }
        _exit(0);
    }
    close(sv[0]);
    long got = 0;
    // As an X server reads: epoll, then reads until EAGAIN.
    int ep = epoll_create1(0);
    struct epoll_event ev = { .events = EPOLLIN, .data.fd = sv[1] };
    epoll_ctl(ep, EPOLL_CTL_ADD, sv[1], &ev);
    fcntl(sv[1], F_SETFL, O_NONBLOCK);
    long waits = 0;
    while (got < total) {
        struct epoll_event out;
        if (epoll_wait(ep, &out, 1, 5000) <= 0) break;
        waits++;
        for (ssize_t n; (n = read(sv[1], buf, sizeof buf)) > 0;) got += n;
    }
    fprintf(stderr, "%ld epoll waits\n", waits);
    wait(NULL);
    clock_gettime(CLOCK_MONOTONIC, &b);
    double s = (b.tv_sec - a.tv_sec) + (b.tv_nsec - a.tv_nsec) / 1e9;
    printf("sndbuf %d rcvbuf %d: %.0f MB/s\n", snd, rcv, got / s / 1e6);
    return got == total ? 0 : 1;
}
