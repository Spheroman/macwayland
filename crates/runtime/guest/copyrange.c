// copy_file_range the way Proton copies its DLLs into a prefix (open the
// destination with O_TRUNC, copy from both files' positions until the
// source's size is done), then fsync it and check it byte for byte.
// argv[1] is the source, argv[2] the destination.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>

#define CHECK(cond) do { if (!(cond)) { printf("FAIL line %d: %s (errno %d)\n", __LINE__, #cond, errno); return 1; } } while (0)

int main(int argc, char **argv) {
    CHECK(argc == 3);
    int src = open(argv[1], O_RDONLY);
    CHECK(src >= 0);
    struct stat st;
    CHECK(fstat(src, &st) == 0);
    int dst = open(argv[2], O_WRONLY | O_CREAT | O_TRUNC, 0644);
    CHECK(dst >= 0);
    off_t left = st.st_size;
    int calls = 0;
    while (left > 0) {
        long n = syscall(SYS_copy_file_range, src, NULL, dst, NULL, (size_t)left, 0);
        CHECK(n > 0);
        left -= n;
        calls++;
    }
    CHECK(syscall(SYS_copy_file_range, src, NULL, dst, NULL, (size_t)1 << 20, 0) == 0);
    CHECK(lseek(dst, 0, SEEK_CUR) == st.st_size);
    CHECK(fsync(dst) == 0);
    CHECK(close(dst) == 0);

    static char a[1 << 16], b[1 << 16];
    dst = open(argv[2], O_RDONLY);
    CHECK(dst >= 0 && lseek(src, 0, SEEK_SET) == 0);
    for (;;) {
        ssize_t x = read(src, a, sizeof a), y = read(dst, b, sizeof b);
        CHECK(x == y && x >= 0 && memcmp(a, b, x) == 0);
        if (x == 0)
            break;
    }
    printf("copyrange ok, %ld bytes in %d calls\n", (long)st.st_size, calls);
    return 0;
}
