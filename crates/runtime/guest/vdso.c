// The vDSO's pages: madvise(MADV_DONTNEED) over its image leaves it as it
// was (FEX drops neighbouring reservations so), so clock_gettime still
// works; its data page can't be made writable (it's every process's).
// Then the same in the program again, exec'd, whose vDSO is mapped into a
// VM that runs already. Prints "ok".
#define _GNU_SOURCE
#include <elf.h>
#include <errno.h>
#include <stdio.h>
#include <string.h>
#include <sys/auxv.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

#define PAGE 4096
#define CHECK(c) do { if (!(c)) { printf("FAIL line %d: %s (errno %d)\n", __LINE__, #c, errno); return 1; } } while (0)

static long long ns(struct timespec t) { return t.tv_sec * 1000000000LL + t.tv_nsec; }

int main(int argc, char **argv) {
    const Elf64_Ehdr *eh = (const Elf64_Ehdr *)getauxval(AT_SYSINFO_EHDR);
    CHECK(eh != 0);
    unsigned long end = 0;
    const Elf64_Phdr *ph = (const Elf64_Phdr *)((const char *)eh + eh->e_phoff);
    for (int i = 0; i < eh->e_phnum; i++)
        if (ph[i].p_type == PT_LOAD && ph[i].p_vaddr + ph[i].p_memsz > end) end = ph[i].p_vaddr + ph[i].p_memsz;
    unsigned long len = (end + PAGE - 1) & ~(unsigned long)(PAGE - 1);
    CHECK(len > 0);
    CHECK(madvise((void *)eh, len, MADV_DONTNEED) == 0);
    CHECK(eh->e_ident[EI_MAG0] == ELFMAG0 && eh->e_ident[EI_MAG1] == ELFMAG1);
    struct timespec v, s;
    CHECK(clock_gettime(CLOCK_REALTIME, &v) == 0);
    CHECK(syscall(SYS_clock_gettime, CLOCK_REALTIME, &s) == 0);
    long long d = ns(s) - ns(v);
    CHECK(d > -1000000000LL && d < 1000000000LL);
    // The data page is the page below the image.
    void *vvar = (char *)eh - PAGE;
    CHECK(mprotect(vvar, PAGE, PROT_READ | PROT_WRITE) == -1 && errno == EACCES);
    if (argc < 2 || strcmp(argv[1], "again") != 0) {
        char *args[] = {argv[0], "again", 0};
        execv("/proc/self/exe", args);
        CHECK(!"execv");
    }
    printf("ok\n");
    return 0;
}
