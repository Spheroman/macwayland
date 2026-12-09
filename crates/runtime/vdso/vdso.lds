/* The vDSO's layout (vdso.c), after Linux's arch/arm64/kernel/vdso/vdso.lds.S:
   one read-only, executable image at 0, with the data page (vvar) mapped
   just below it, and the symbols at Linux's version. */
SECTIONS
{
    PROVIDE(_vvar = . - 4096);
    . = SIZEOF_HEADERS;

    .hash           : { *(.hash) }          :text
    .gnu.hash       : { *(.gnu.hash) }
    .dynsym         : { *(.dynsym) }
    .dynstr         : { *(.dynstr) }
    .gnu.version    : { *(.gnu.version) }
    .gnu.version_d  : { *(.gnu.version_d) }
    .gnu.version_r  : { *(.gnu.version_r) }

    .dynamic        : { *(.dynamic) }       :text :dynamic

    .rodata         : { *(.rodata*) }       :text
    .text           : { *(.text*) }

    /DISCARD/       : { *(.data .data.* .bss .bss.* .note.* .comment .eh_frame* .rela.*) }
    .got            : { *(.got .got.plt) }  :text
}

PHDRS
{
    text    PT_LOAD     FLAGS(5) FILEHDR PHDRS;
    dynamic PT_DYNAMIC  FLAGS(4);
}

VERSION
{
    LINUX_2.6.39 {
    global:
        __kernel_rt_sigreturn;
        __kernel_gettimeofday;
        __kernel_clock_gettime;
        __kernel_clock_getres;
    local: *;
    };
}
