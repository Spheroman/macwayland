// mremap: private memory shrunk, grown in place, moved and copied; shared
// memory (a memfd) grown after ftruncate, as wineserver grows its session,
// still the memory another process maps, and grown in place again and
// again; MREMAP_FIXED. Prints "ok".
#define _GNU_SOURCE
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <unistd.h>

#define PAGE 4096
#define CHECK(c) do { if (!(c)) { printf("FAIL line %d: %s\n", __LINE__, #c); return 1; } } while (0)

int main(void) {
    // Private: grown where it is, when what follows is free.
    char *a = mmap(NULL, 8 * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(a != MAP_FAILED);
    CHECK(munmap(a + PAGE, 7 * PAGE) == 0);
    strcpy(a, "private");
    char *b = mremap(a, PAGE, 4 * PAGE, 0);
    CHECK(b == a && strcmp(b, "private") == 0);
    b[4 * PAGE - 1] = 'x';
    // Moved when it can't grow: a page in the way.
    char *block = mmap(b + 4 * PAGE, PAGE, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0);
    CHECK(block == b + 4 * PAGE);
    CHECK(mremap(b, 4 * PAGE, 16 * PAGE, 0) == MAP_FAILED);
    char *c = mremap(b, 4 * PAGE, 16 * PAGE, MREMAP_MAYMOVE);
    CHECK(c != MAP_FAILED && c != b && strcmp(c, "private") == 0 && c[4 * PAGE - 1] == 'x' && c[15 * PAGE] == 0);
    // Shrunk.
    CHECK(mremap(c, 16 * PAGE, 2 * PAGE, 0) == c);
    // MREMAP_FIXED.
    char *d = mmap(NULL, 2 * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(mremap(c, 2 * PAGE, 2 * PAGE, MREMAP_MAYMOVE | MREMAP_FIXED, d) == d && strcmp(d, "private") == 0);

    // Shared: a memfd grown, then mapped by a child.
    int fd = memfd_create("session", 0);
    CHECK(fd >= 0 && ftruncate(fd, 16 * PAGE) == 0);
    char *s = mmap(NULL, 16 * PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    CHECK(s != MAP_FAILED);
    strcpy(s, "first");
    mmap(s + 16 * PAGE, PAGE, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0);
    CHECK(ftruncate(fd, 64 * PAGE) == 0);
    char *t = mremap(s, 16 * PAGE, 64 * PAGE, MREMAP_MAYMOVE);
    CHECK(t != MAP_FAILED && strcmp(t, "first") == 0);
    strcpy(t + 40 * PAGE, "grown");
    pid_t child = fork();
    if (child == 0) {
        char *u = mmap(NULL, 64 * PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
        if (u == MAP_FAILED || strcmp(u, "first") || strcmp(u + 40 * PAGE, "grown")) _exit(1);
        strcpy(u + 50 * PAGE, "child");
        _exit(0);
    }
    int status;
    CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    CHECK(strcmp(t + 50 * PAGE, "child") == 0);
    // Grown in place too.
    CHECK(munmap(t + 32 * PAGE, 32 * PAGE) == 0);
    char *v = mremap(t, 32 * PAGE, 64 * PAGE, 0);
    CHECK(v == t && strcmp(v + 50 * PAGE, "child") == 0);
    // Grown in place again and again, a page at a time, MREMAP_MAYMOVE as
    // wineserver asks: the whole is one mapping each time.
    CHECK(munmap(v + 32 * PAGE, 32 * PAGE) == 0);
    for (int n = 33; n <= 64; n++) {
        CHECK(mremap(v, (n - 1) * PAGE, n * PAGE, MREMAP_MAYMOVE) == v);
    }
    CHECK(strcmp(v + 50 * PAGE, "child") == 0);
    // A private, read-only view of the memfd sees later writes to it, as on
    // Linux (wineserver's clients read its session object so).
    char *view = mmap(NULL, PAGE, PROT_READ, MAP_PRIVATE, fd, 0);
    CHECK(view != MAP_FAILED);
    strcpy(v, "later");
    CHECK(strcmp(view, "later") == 0);
    printf("ok\n");
    return 0;
}
