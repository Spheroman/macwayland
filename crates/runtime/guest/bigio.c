// A read or write of a regular file moves all it was asked to (up to EOF),
// however long, as on Linux. Wine loads a DLL whose sections aren't
// page-aligned in the file with one pread per section into an anonymous
// mapping, and doesn't look at the count (dlls/ntdll/unix/virtual.c,
// map_file_into_view): a Unity game's 27 MB .text came back cut at 16 MB,
// the rest zeros. Here: write, pwrite, read and pread of 40 MB at once, the
// reads into fresh anonymous memory as Wine's are.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>

#define CHECK(c) do { if (!(c)) { fprintf(stderr, "failed: %s (line %d, errno %d)\n", #c, __LINE__, errno); exit(1); } } while (0)
#define LEN (40L << 20)

static void fill(unsigned char *p, long len, unsigned seed) {
    for (long i = 0; i < len; i += 4096) memset(p + i, (int)((i >> 12) * 7 + seed) | 1, 4096);
}

static void same(const unsigned char *a, const unsigned char *b, long len) {
    for (long i = 0; i < len; i += 4096)
        if (memcmp(a + i, b + i, 4096)) {
            fprintf(stderr, "differs at %#lx\n", i);
            exit(1);
        }
}

static unsigned char *anon(void) {
    unsigned char *p = mmap(NULL, LEN, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(p != MAP_FAILED);
    return p;
}

int main(void) {
    char name[] = "/tmp/macwl-bigio-XXXXXX";
    int fd = mkstemp(name);
    CHECK(fd >= 0);
    unlink(name);
    unsigned char *src = anon(), *dst = anon();

    fill(src, LEN, 1);
    CHECK(write(fd, src, LEN) == LEN);
    CHECK(lseek(fd, 0, SEEK_CUR) == LEN);
    CHECK(lseek(fd, 0, SEEK_SET) == 0);
    CHECK(read(fd, dst, LEN) == LEN);
    CHECK(lseek(fd, 0, SEEK_CUR) == LEN);
    same(src, dst, LEN);

    // At an odd offset, as a section's PointerToRawData is (0x400).
    fill(src, LEN, 2);
    CHECK(pwrite(fd, src, LEN, 0x400) == LEN);
    CHECK(munmap(dst, LEN) == 0);
    dst = anon();
    CHECK(pread(fd, dst, LEN, 0x400) == LEN);
    same(src, dst, LEN);

    // Up to the end of the file and no further.
    CHECK(pread(fd, dst, LEN, 0x800) == LEN - 0x400);
    CHECK(lseek(fd, 0, SEEK_CUR) == LEN);
    puts("bigio ok");
    return 0;
}
