// User reads of the ID registers (Linux's emulation, HWCAP_CPUID): MIDR_EL1
// is the CPU's, MPIDR_EL1 Linux's, the features the runtime doesn't give
// guests hidden (SME, SVE, MTE, pointer authentication), and HWCAP says so.
// AFP is shown when the CPU has it, and FPCR.AH works: FEX relies on it for
// x86's reciprocal estimates when RPRES is there.
#include <stdint.h>
#include <stdio.h>
#include <sys/auxv.h>

#define CHECK(cond) do { if (!(cond)) { printf("FAIL line %d: %s\n", __LINE__, #cond); return 1; } } while (0)
#define MRS(reg) ({ uint64_t v; __asm__ volatile("mrs %0, " reg : "=r"(v)); v; })

static float rsqrt_estimate(float x) {
    float r;
    __asm__ volatile("frsqrte %s0, %s1" : "=w"(r) : "w"(x));
    return r;
}

int main(void) {
    CHECK(getauxval(AT_HWCAP) & (1 << 11)); // HWCAP_CPUID
    uint64_t midr = MRS("MIDR_EL1");
    CHECK((midr >> 24) == 0x61); // Apple
    CHECK(MRS("MPIDR_EL1") == 0x80000000);
    uint64_t pfr0 = MRS("ID_AA64PFR0_EL1");
    CHECK((pfr0 & 0xff) == 0x11);           // EL0, EL1: AArch64
    CHECK(((pfr0 >> 32) & 0xf) == 0);       // no SVE
    uint64_t pfr1 = MRS("ID_AA64PFR1_EL1");
    CHECK(((pfr1 >> 24) & 0xf) == 0);       // no SME
    CHECK(((pfr1 >> 8) & 0xf) == 0);        // no MTE
    uint64_t isar0 = MRS("ID_AA64ISAR0_EL1");
    CHECK(((isar0 >> 20) & 0xf) >= 2);      // LSE atomics
    uint64_t isar1 = MRS("ID_AA64ISAR1_EL1");
    CHECK((isar1 & (0xffull << 4 | 0xffull << 24)) == 0); // no pointer auth
    CHECK(MRS("S3_0_C0_C3_0") == 0);        // an AArch32 one: 0
    uint64_t isar2 = MRS("S3_0_C0_C6_2");   // ID_AA64ISAR2_EL1
    uint64_t mmfr1 = MRS("ID_AA64MMFR1_EL1");
    CHECK((mmfr1 & ~(0xfull << 44)) == 0);  // AFP alone, as Linux shows
    if ((isar2 >> 4) & 0xf)                 // RPRES: then the CPU has AFP
        CHECK((mmfr1 >> 44) & 0xf);
    if ((mmfr1 >> 44) & 0xf) {
        // FPCR.AH sticks, and with RPRES makes estimates 12-bit: 1/sqrt(1)
        // is 511/512 with 8 bits.
        uint64_t fpcr = MRS("FPCR");
        __asm__ volatile("msr fpcr, %0" :: "r"(fpcr | 2));
        CHECK(MRS("FPCR") & 2);
        float r = rsqrt_estimate(1.0f);
        __asm__ volatile("msr fpcr, %0" :: "r"(fpcr));
        if ((isar2 >> 4) & 0xf)
            CHECK(r > 0.9995f && r <= 1.0f);
    }
    puts("cpuid ok");
    return 0;
}
