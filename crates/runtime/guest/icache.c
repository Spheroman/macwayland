// Cache maintenance (DC CVAU, IC IVAU: __builtin___clear_cache) on code
// pages not yet touched, or no longer writable: the fault it takes says
// WnR, but it's no write (ESR's CM bit). LLVM's JIT (lavapipe's shader
// compiler) clears the cache of code it has just made read-execute.
#define _GNU_SOURCE
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>

#define CHECK(cond) do { if (!(cond)) { printf("FAIL line %d: %s\n", __LINE__, #cond); return 1; } } while (0)

int main(void) {
    size_t len = 16 << 12;
    // Never touched: no page is there yet.
    char *fresh = mmap(0, len, PROT_READ | PROT_EXEC, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(fresh != MAP_FAILED);
    __builtin___clear_cache(fresh, fresh + len);
    // Written, then made read-execute, as a JIT does.
    char *code = mmap(0, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(code != MAP_FAILED);
    static const unsigned ret = 0xd65f03c0; // ret
    for (size_t i = 0; i < len; i += 4)
        memcpy(code + i, &ret, 4);
    CHECK(mprotect(code, len, PROT_READ | PROT_EXEC) == 0);
    __builtin___clear_cache(code, code + len);
    ((void (*)(void))code)();
    puts("icache ok");
    return 0;
}
