#!/bin/sh
# Build the guest vDSO (crates/runtime/vdso/vdso.c) into
# crates/runtime/vdso/vdso.so, which the runtime embeds and which is checked
# in, so building the runtime needs no cross toolchain. Uses the flake's dev
# shell's aarch64-linux-musl toolchain. Checks that the image needs no
# relocation (nothing relocates a vDSO) and has nothing writable.
set -e
root=$(cd "$(dirname "$0")/.." && pwd)
if ! command -v aarch64-unknown-linux-musl-gcc >/dev/null; then
    exec nix develop "$root" -c "$0" "$@"
fi
dir="$root/crates/runtime/vdso"
aarch64-unknown-linux-musl-gcc -O2 -Wall -fPIC -ffreestanding -fno-stack-protector -fno-asynchronous-unwind-tables -fomit-frame-pointer -fzero-call-used-regs=skip \
    -nostdlib -shared -Wl,-T,"$dir/vdso.lds" -Wl,-soname=linux-vdso.so.1 -Wl,--hash-style=both \
    -Wl,-z,max-page-size=4096 -Wl,-z,noexecstack -Wl,--no-undefined -Wl,--build-id=none \
    -o "$dir/vdso.so" "$dir/vdso.c"
aarch64-unknown-linux-musl-strip --strip-unneeded "$dir/vdso.so"
if aarch64-unknown-linux-musl-readelf -r "$dir/vdso.so" | grep -q 'R_AARCH64'; then
    echo "vdso.so has relocations" >&2
    exit 1
fi
if aarch64-unknown-linux-musl-readelf -lW "$dir/vdso.so" | grep LOAD | grep -q ' RW'; then
    echo "vdso.so has a writable segment" >&2
    exit 1
fi
echo "crates/runtime/vdso/vdso.so ($(wc -c < "$dir/vdso.so") bytes)"
