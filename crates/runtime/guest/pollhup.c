// poll reports POLLHUP on a pipe whose writer closed, and POLLRDHUP when
// asked, whatever events were asked for (FEXServer waits on POLLPRI |
// POLLRDHUP for its watch pipe to close). Prints the revents seen.
#define _GNU_SOURCE
#include <poll.h>
#include <stdio.h>
#include <sys/socket.h>
#include <unistd.h>

static void show(const char *what, int fd, short events) {
    struct pollfd p = { .fd = fd, .events = events };
    int n = poll(&p, 1, 1000);
    printf("%s n=%d revents=%#x\n", what, n, p.revents);
}

int main(void) {
    int fds[2];
    pipe(fds);
    show("pipe-open", fds[0], POLLPRI | POLLRDHUP);
    close(fds[1]);
    show("pipe-pri-rdhup", fds[0], POLLPRI | POLLRDHUP);
    show("pipe-in", fds[0], POLLIN);
    int sv[2];
    socketpair(AF_UNIX, SOCK_STREAM, 0, sv);
    close(sv[1]);
    show("sock-pri-rdhup", sv[0], POLLPRI | POLLRDHUP);
    return 0;
}
