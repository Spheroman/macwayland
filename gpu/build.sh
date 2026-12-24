#!/bin/sh
# Build the GPU's Mac side (docs/gpu.md): virglrenderer for macOS with
# gpu/virglrenderer-macos.patch, and KosmicKrisp from Mesa main
# (gpu/kosmickrisp-main.nix). Prints the environment macwl-run needs for
# the render node (eval it, or see gpu/run.sh):
#   MACWL_GPU                    libvirglrenderer.1.dylib and virgl_render_server
#   VK_ICD_FILENAMES             KosmicKrisp, for the render server
#   MACWL_GPU_DYLD_LIBRARY_PATH  the Vulkan loader, for the render server
#   MESA_KK_EXPERIMENTAL         custom border colours (Zink wants them)
# MESA_KK_D3D_FLOAT=1 gives shaders D3D's float rules (faster; ours,
# gpu/kosmickrisp-macwl/0004); scripts/steam/run.sh sets it, as it's right
# for D3D games only, not for every client of the render server.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
out=$here/../target/gpu
rev=01637fc   # virglrenderer main, 2026-11-11
mkdir -p "$out/bin" "$out/roots"
patch=$here/virglrenderer-macos.patch
if [ ! -x "$out/virglrenderer/build/vtest/virgl_test_server" ] || [ "$patch" -nt "$out/virglrenderer/build/vtest/virgl_test_server" ]; then
    if [ ! -d "$out/virglrenderer/.git" ]; then
        rm -rf "$out/virglrenderer"
        git clone -q https://gitlab.freedesktop.org/virgl/virglrenderer.git "$out/virglrenderer"
    fi
    git -C "$out/virglrenderer" checkout -q -f "$rev"
    # (Files the patch adds stay behind, untracked, and would stop it
    # applying; the build directory is left alone.)
    git -C "$out/virglrenderer" clean -q -f -- src vtest
    git -C "$out/virglrenderer" apply "$patch"
    (cd "$out/virglrenderer" && nix-shell "$here/build-shell.nix" --run \
        '[ -d build ] || meson setup build -Dvrend=false -Dvenus=true -Drender-server-mode=process; ninja -C build') >&2
    # Built from this patch (ninja needn't relink the test server).
    touch "$out/virglrenderer/build/vtest/virgl_test_server"
fi
ln -sf ../virglrenderer/build/src/libvirglrenderer.1.dylib "$out/bin/"
ln -sf ../virglrenderer/build/server/virgl_render_server "$out/bin/"
# Everything from Nix is a GC root, so a collection doesn't take it while
# it's in use, and is built once: `nixpkgs` floats with the registry, and
# building again on every bump would fetch a new world (or rebuild Mesa).
# root LINK ARGS...: nix build ARGS into roots/LINK unless LINK is there
# (Nix names a non-default output's link LINK-OUTPUT: linux-glibc-dev;
# remove roots/ to move to the registry's current nixpkgs.)
root() {
    link=$1
    shift
    [ -e "$out/roots/$link" ] || nix build --out-link "$out/roots/${link%-bin}" "$@" >&2
}
# KosmicKrisp again only when its recipe or patches change.
kkstamp=$out/roots/.kk-main
if [ ! -e "$out/roots/kk-main" ] || [ ! -e "$kkstamp" ] || [ -n "$(find "$here/kosmickrisp-main.nix" "$here/kosmickrisp-transform-feedback" "$here/kosmickrisp-macwl" "$here/kosmickrisp-gpl" -newer "$kkstamp" | head -1)" ]; then
    nix build --out-link "$out/roots/kk-main" --impure -f "$here/kosmickrisp-main.nix" >&2
    touch "$kkstamp"
fi
root vulkan-loader nixpkgs#vulkan-loader
# fencebench for Linux (glibc, from nixpkgs' cache: no Linux builder needed)
# and for macOS, to compare (docs/gpu.md, step 2).
# (drawbench too, its shaders compiled to SPIR-V with glslang.)
for src in "$here/drawbench.c" "$here/keyframe.c" "$here/shaders/draw.vert" "$here/shaders/draw.frag"; do
    [ "$src" -nt "$out/drawbench-linux" ] && rm -f "$out/fencebench-linux"
done
if [ ! -x "$out/fencebench-linux" ] || [ "$here/fencebench.c" -nt "$out/fencebench-linux" ]; then
    root glslang-bin nixpkgs#glslang
    for stage in vert frag; do
        "$(readlink "$out/roots/glslang-bin")/bin/glslangValidator" -V --vn "draw_$stage" -o "$out/draw.$stage.h" "$here/shaders/draw.$stage" >&2
    done
    root linux-glibc --max-jobs 0 "nixpkgs#legacyPackages.aarch64-linux.glibc^out,dev"
    root linux-vulkan-loader --max-jobs 0 "nixpkgs#legacyPackages.aarch64-linux.vulkan-loader^out"
    root vulkan-headers nixpkgs#vulkan-headers
    root lld nixpkgs#llvmPackages.lld
    gl=$(readlink "$out/roots/linux-glibc")
    clang --target=aarch64-unknown-linux-gnu -O2 -nostdinc -isystem "$(readlink "$out/roots/linux-glibc-dev")/include" \
        -isystem "$(clang -print-resource-dir)/include" -I "$(readlink "$out/roots/vulkan-headers")/include" \
        -c "$here/fencebench.c" -o "$out/fencebench.o"
    "$(readlink "$out/roots/lld")/bin/ld.lld" -o "$out/fencebench-linux" --dynamic-linker="$gl/lib/ld-linux-aarch64.so.1" \
        -rpath "$gl/lib" -rpath "$(readlink "$out/roots/linux-vulkan-loader")/lib" \
        "$gl/lib/crt1.o" "$gl/lib/crti.o" "$out/fencebench.o" -L"$gl/lib" -L"$(readlink "$out/roots/linux-vulkan-loader")/lib" \
        -lvulkan -lc "$gl/lib/crtn.o"
    clang -O2 -I "$(readlink "$out/roots/vulkan-headers")/include" "$here/fencebench.c" \
        -L "$(readlink "$out/roots/vulkan-loader")/lib" -lvulkan -Wl,-rpath,"$(readlink "$out/roots/vulkan-loader")/lib" \
        -o "$out/fencebench-mac"
    clang --target=aarch64-unknown-linux-gnu -O2 -nostdinc -isystem "$(readlink "$out/roots/linux-glibc-dev")/include" \
        -isystem "$(clang -print-resource-dir)/include" -I "$(readlink "$out/roots/vulkan-headers")/include" -I "$out" \
        -c "$here/drawbench.c" -o "$out/drawbench.o"
    "$(readlink "$out/roots/lld")/bin/ld.lld" -o "$out/drawbench-linux" --dynamic-linker="$gl/lib/ld-linux-aarch64.so.1" \
        -rpath "$gl/lib" -rpath "$(readlink "$out/roots/linux-vulkan-loader")/lib" \
        "$gl/lib/crt1.o" "$gl/lib/crti.o" "$out/drawbench.o" -L"$gl/lib" -L"$(readlink "$out/roots/linux-vulkan-loader")/lib" \
        -lvulkan -lc -lm "$gl/lib/crtn.o"
    # keyframe (Linux only: a Wayland client): libwayland and xdg-shell.
    root linux-wayland --max-jobs 0 "nixpkgs#legacyPackages.aarch64-linux.wayland^out,dev"
    root wayland-protocols --max-jobs 0 "nixpkgs#legacyPackages.aarch64-linux.wayland-protocols"
    root wayland-scanner-bin nixpkgs#wayland-scanner
    xdg=$(readlink "$out/roots/wayland-protocols")/share/wayland-protocols/stable/xdg-shell/xdg-shell.xml
    scanner=$(readlink "$out/roots/wayland-scanner-bin")/bin/wayland-scanner
    "$scanner" client-header "$xdg" "$out/xdg-shell-client-protocol.h"
    "$scanner" private-code "$xdg" "$out/xdg-shell-protocol.c"
    wl=$(readlink "$out/roots/linux-wayland")
    for c in "$here/keyframe.c" "$out/xdg-shell-protocol.c"; do
        clang --target=aarch64-unknown-linux-gnu -O2 -nostdinc -isystem "$(readlink "$out/roots/linux-glibc-dev")/include" \
            -isystem "$(clang -print-resource-dir)/include" -I "$(readlink "$out/roots/vulkan-headers")/include" \
            -I "$(readlink "$out/roots/linux-wayland-dev")/include" -I "$out" -c "$c" -o "$out/$(basename "$c" .c).o"
    done
    "$(readlink "$out/roots/lld")/bin/ld.lld" -o "$out/keyframe-linux" --dynamic-linker="$gl/lib/ld-linux-aarch64.so.1" \
        -rpath "$gl/lib" -rpath "$(readlink "$out/roots/linux-vulkan-loader")/lib" -rpath "$wl/lib" \
        "$gl/lib/crt1.o" "$gl/lib/crti.o" "$out/keyframe.o" "$out/xdg-shell-protocol.o" -L"$gl/lib" \
        -L"$(readlink "$out/roots/linux-vulkan-loader")/lib" -L"$wl/lib" -lvulkan -lwayland-client -lc "$gl/lib/crtn.o"
    clang -O2 -I "$(readlink "$out/roots/vulkan-headers")/include" -I "$out" "$here/drawbench.c" \
        -L "$(readlink "$out/roots/vulkan-loader")/lib" -lvulkan -Wl,-rpath,"$(readlink "$out/roots/vulkan-loader")/lib" \
        -o "$out/drawbench-mac"
fi
# gbmshare (docs/gpu.md, "Real apps"): a GBM dma-buf between two processes.
if [ ! -x "$out/gbmshare-linux" ] || [ "$here/gbmshare.c" -nt "$out/gbmshare-linux" ]; then
    root linux-glibc --max-jobs 0 "nixpkgs#legacyPackages.aarch64-linux.glibc^out,dev"
    root linux-libgbm --max-jobs 0 "nixpkgs#legacyPackages.aarch64-linux.libgbm^out"
    root lld nixpkgs#llvmPackages.lld
    gl=$(readlink "$out/roots/linux-glibc")
    gbm=$(readlink "$out/roots/linux-libgbm")
    clang --target=aarch64-unknown-linux-gnu -O2 -nostdinc -isystem "$(readlink "$out/roots/linux-glibc-dev")/include" \
        -isystem "$(clang -print-resource-dir)/include" -c "$here/gbmshare.c" -o "$out/gbmshare.o"
    "$(readlink "$out/roots/lld")/bin/ld.lld" -o "$out/gbmshare-linux" --dynamic-linker="$gl/lib/ld-linux-aarch64.so.1" \
        -rpath "$gl/lib" -rpath "$gbm/lib" "$gl/lib/crt1.o" "$gl/lib/crti.o" "$out/gbmshare.o" -L"$gl/lib" -L"$gbm/lib" \
        -lgbm -lc "$gl/lib/crtn.o"
fi
# modifiers (Linux): VK_EXT_image_drm_format_modifier as the GPU offers it;
# ringwrap: a queue waited on 3 GiB of commands after it was last used.
for t in modifiers ringwrap; do
[ -x "$out/$t-linux" ] && [ ! "$here/$t.c" -nt "$out/$t-linux" ] && continue
    root linux-glibc --max-jobs 0 "nixpkgs#legacyPackages.aarch64-linux.glibc^out,dev"
    root linux-vulkan-loader --max-jobs 0 "nixpkgs#legacyPackages.aarch64-linux.vulkan-loader^out"
    root vulkan-headers nixpkgs#vulkan-headers
    root lld nixpkgs#llvmPackages.lld
    gl=$(readlink "$out/roots/linux-glibc")
    clang --target=aarch64-unknown-linux-gnu -O2 -nostdinc -isystem "$(readlink "$out/roots/linux-glibc-dev")/include" \
        -isystem "$(clang -print-resource-dir)/include" -I "$(readlink "$out/roots/vulkan-headers")/include" \
        -c "$here/$t.c" -o "$out/$t.o"
    "$(readlink "$out/roots/lld")/bin/ld.lld" -o "$out/$t-linux" --dynamic-linker="$gl/lib/ld-linux-aarch64.so.1" \
        -rpath "$gl/lib" -rpath "$(readlink "$out/roots/linux-vulkan-loader")/lib" \
        "$gl/lib/crt1.o" "$gl/lib/crti.o" "$out/$t.o" -L"$gl/lib" -L"$(readlink "$out/roots/linux-vulkan-loader")/lib" \
        -lvulkan -lc "$gl/lib/crtn.o"
done
# shareimage (Linux), and the shared-images layer it runs with
# (gpu/sharedimages.c): images and timeline semaphores shared between two
# devices of a process, as Wine shares D3D11 and D3D12 textures.
if [ ! -x "$out/shareimage-linux" ] || [ "$here/shareimage.c" -nt "$out/shareimage-linux" ] ||
    [ "$here/sharedimages.c" -nt "$out/layer/libVkLayer_MACWL_shared_images.so" ] ||
    [ "$here/sharedimages.json" -nt "$out/layer/macwl_shared_images.json" ]; then
    root linux-glibc --max-jobs 0 "nixpkgs#legacyPackages.aarch64-linux.glibc^out,dev"
    root linux-vulkan-loader --max-jobs 0 "nixpkgs#legacyPackages.aarch64-linux.vulkan-loader^out"
    root vulkan-headers nixpkgs#vulkan-headers
    root lld nixpkgs#llvmPackages.lld
    gl=$(readlink "$out/roots/linux-glibc")
    vl=$(readlink "$out/roots/linux-vulkan-loader")
    lld=$(readlink "$out/roots/lld")/bin/ld.lld
    for f in shareimage sharedimages; do
        clang --target=aarch64-unknown-linux-gnu -O2 -fPIC -fvisibility=hidden -nostdinc \
            -isystem "$(readlink "$out/roots/linux-glibc-dev")/include" -isystem "$(clang -print-resource-dir)/include" \
            -I "$(readlink "$out/roots/vulkan-headers")/include" -c "$here/$f.c" -o "$out/$f.o"
    done
    "$lld" -o "$out/shareimage-linux" --dynamic-linker="$gl/lib/ld-linux-aarch64.so.1" -rpath "$gl/lib" -rpath "$vl/lib" \
        "$gl/lib/crt1.o" "$gl/lib/crti.o" "$out/shareimage.o" -L"$gl/lib" -L"$vl/lib" -lvulkan -lc "$gl/lib/crtn.o"
    mkdir -p "$out/layer"
    "$lld" -shared -soname libVkLayer_MACWL_shared_images.so -o "$out/layer/libVkLayer_MACWL_shared_images.so" \
        "$out/sharedimages.o" -L"$gl/lib" -lc
    cp "$here/sharedimages.json" "$out/layer/macwl_shared_images.json"
fi
kk=$(readlink "$out/roots/kk-main")
loader=$(readlink "$out/roots/vulkan-loader")
echo "export MACWL_GPU=$(cd "$out/bin" && pwd)"
echo "export VK_ICD_FILENAMES=$kk/share/vulkan/icd.d/kosmickrisp_mesa_icd.aarch64.json"
echo "export MACWL_GPU_DYLD_LIBRARY_PATH=$loader/lib"
echo "export MESA_KK_EXPERIMENTAL=\${MESA_KK_EXPERIMENTAL-custom_border}"
