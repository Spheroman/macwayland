#!/bin/sh
# Set up Valve's arm64 Linux Steam client for macwl-run (docs/steam.md):
#
#   scripts/steam/setup.sh
#
# Everything goes in $MACWL_STEAM (default ~/Documents/macwayland-steam):
#   pkg/     the client's packages, from Valve's CDN only
#            (client-update.steamstatic.com), each checked against the
#            manifest's SHA-256
#   home/    the guest's $HOME: Steam in home/.local/share/Steam, the
#            launcher in home/bin
#   root/    the guest's /: the Steam Runtime (steamrt3c) Steam ships, laid
#            out from its mtree, with nixpkgs' glibc and Mesa in it (as
#            pressure-vessel brings a newer host's)
#   roots/   Nix GC roots for what the guest uses from nixpkgs
# Steps already done are skipped: rm -rf root/ to build the root again
# (after Steam updates its runtime), STEAM_REFETCH=1 to fetch the manifest
# again. Needs nix, curl, unzip, python3.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
S=${MACWL_STEAM:-$HOME/Documents/macwayland-steam}
CDN=https://client-update.steamstatic.com
MANIFEST=steam_client_publicbeta_linuxarm64
mkdir -p "$S/pkg" "$S/roots" "$S/home/bin"
py() { python3 -I "$here/steamroot.py" "$@"; }
# macwl-run, for the steps that run in the guest (ldconfig).
(cd "$here/../.." && cargo build -q -p macwl-runtime && scripts/sign-hv.sh target/debug/macwl-run >/dev/null 2>&1)

# From nixpkgs (aarch64-linux, from the binary cache): Xwayland, Mesa, xrdb,
# openbox (a window manager), a cursor theme,
# and Python for Valve's FEX compatibility layer (a Python script, which
# on other systems runs with the host's).
root() {
    # (Nix names a non-default output's link LINK-OUTPUT.)
    for l in "$S/roots/$1" "$S/roots/$1"-*; do
        if [ -e "$l" ]; then readlink "$l"; return; fi
    done
    nix build --max-jobs 0 --out-link "$S/roots/$1" "nixpkgs#legacyPackages.$2" >&2
    for l in "$S/roots/$1" "$S/roots/$1"-*; do
        if [ -e "$l" ]; then readlink "$l"; return; fi
    done
}
xwayland=$(root xwayland aarch64-linux.xwayland)
mesa=$(root mesa aarch64-linux.mesa.out)
xrdb=$(root xrdb aarch64-linux.xorg.xrdb)
openbox=$(root openbox aarch64-linux.openbox)
cursors=$(root cursors aarch64-linux.vanilla-dmz)
python=$(root python3 aarch64-linux.python3)
glibc_bin=$(root glibc aarch64-linux.glibc.bin)
glibc=$(nix-store -q --references "$mesa" | grep -E -- '-glibc-[0-9.]+(-[0-9]+)?$' | head -1)

# The client's packages, from Valve's CDN, checked.
cd "$S/pkg"
if [ ! -e $MANIFEST ] || [ -n "${STEAM_REFETCH:-}" ]; then
    curl -fsS -A macwayland -o $MANIFEST.new "$CDN/$MANIFEST"
    mv $MANIFEST.new $MANIFEST
fi
awk -F'"' '/"file"/{f=$4} /"sha2"/{if (f) {print f, $4; f=""}}' $MANIFEST > list.txt
while read -r file sha; do
    if [ ! -e "$file" ]; then
        curl -fsS -A macwayland -o "$file.part" "$CDN/$file"
        mv "$file.part" "$file"
    fi
    if [ "$(shasum -a 256 "$file" | cut -d' ' -f1)" != "$sha" ]; then
        echo "setup: $file: checksum mismatch" >&2
        rm -f "$file"
        exit 1
    fi
done < list.txt

# Steam, unpacked as its bootstrapper would.
steam=$S/home/.local/share/Steam
if [ ! -e "$steam/steam.sh" ]; then
    mkdir -p "$steam/package"
    while read -r file sha; do unzip -o -qq "$file" -d "$steam"; done < list.txt
    py fixpaths "$steam"
    cp $MANIFEST "$steam/package/"
    while read -r file sha; do ln -f "$file" "$steam/package/$file"; done < list.txt
    echo publicbeta > "$steam/package/beta"
    find "$steam" -name '*.sh' -exec chmod +x {} +
    for f in steam steamwebhelper gldriverquery vulkandriverquery steamsysinfo steam_monitor reaper steamerrorreporter fossilize_replay streaming_client; do
        chmod +x "$steam/steamrtarm64/$f"
    done
    touch "$steam/.steam-enable-steamrt64-client"
    # steam.sh runs steamrt64/steam: the arm64 client.
    [ -L "$steam/steamrt64" ] || { mv "$steam/steamrt64" "$steam/steamrt64.x86-pv"; ln -s steamrtarm64 "$steam/steamrt64"; }
    mkdir -p "$S/home/.steam"
    ln -sfn "$steam" "$S/home/.steam/steam"
    ln -sfn "$steam" "$S/home/.steam/root"
fi

# Where Steam looks for its arm64 launch wrapper (steam-launch-wrapper) when
# it starts a game.
ln -sfn "$steam/linuxarm64" "$S/home/.steam/sdkarm64"
# And the x86 ones Proton's lsteamclient loads (under FEX), as steam.sh
# links them on x86.
ln -sfn "$steam/linux64" "$S/home/.steam/sdk64"
ln -sfn "$steam/linux32" "$S/home/.steam/sdk32"

# The guest's root: the Steam Runtime platform Steam ships.
r=$S/root
if [ ! -e "$r/usr/lib/macwl-mesa" ]; then
    platform=$(ls -d "$steam"/steamrtarm64/pv-runtime/steam-runtime-steamrt/steamrt*_platform_* | tail -1)
    rm -rf "$r"
    py mtree "$platform/usr-mtree.txt.gz" "$platform/files" "$r/usr"
    for d in bin sbin lib lib64; do ln -s usr/$d "$r/$d"; done
    cp -R "$r/usr/etc" "$r/etc"
    mkdir -p "$r/tmp" "$r/run" "$r/var/tmp" "$r/home" "$r/dev" "$r/proc" "$r/sys"
    uid=$(id -u) gid=$(id -g)
    printf 'root:x:0:0:root:/root:/bin/bash\nuser:x:%s:%s:user:%s:/bin/bash\nnobody:x:65534:65534:nobody:/nonexistent:/usr/sbin/nologin\n' "$uid" "$gid" "$S/home" > "$r/etc/passwd"
    printf 'root:x:0:\nuser:x:%s:\nnogroup:x:65534:\n' "$gid" > "$r/etc/group"
    printf '127.0.0.1 localhost\n::1 localhost\n' > "$r/etc/hosts"
    # bwrap (pressure-vessel's container) binds it in.
    uuidgen | tr -d '-' | tr 'A-F' 'a-f' > "$r/etc/machine-id"
    cp /var/run/resolv.conf "$r/etc/resolv.conf"
    tz=$(readlink /etc/localtime | sed 's|.*/zoneinfo/||')
    [ -e "$r/usr/share/zoneinfo/$tz" ] && ln -sfn "/usr/share/zoneinfo/$tz" "$r/etc/localtime"
    # nixpkgs' glibc over the runtime's 2.31 (kept in runtime-glibc-2.31/):
    # backwards compatible, and what its Mesa needs.
    lib=$r/usr/lib/aarch64-linux-gnu
    mkdir -p "$lib/runtime-glibc-2.31"
    for f in $(ls "$glibc/lib" | grep -E '\.so\.[0-9]+$|^ld-linux'); do
        if [ -e "$lib/$f" ] || [ -L "$lib/$f" ]; then mv "$lib/$f" "$lib/runtime-glibc-2.31/"; fi
        cp "$glibc/lib/$f" "$lib/$f"
        chmod 755 "$lib/$f"
    done
    ln -sfn aarch64-linux-gnu/ld-linux-aarch64.so.1 "$r/usr/lib/ld-linux-aarch64.so.1"
    # Its loader reads /etc/ld.so.cache, as a distribution's does: programs
    # started without our LD_LIBRARY_PATH (Steam's games) find the libraries.
    py ldcache "$lib/ld-linux-aarch64.so.1"
    # Mesa's GL vendor libraries (glvnd's) in place of the runtime's 20.3,
    # which ships without drivers; their dependencies ahead of the
    # runtime's older ones.
    mkdir -p "$lib/runtime-mesa-20.3"
    for f in libGLX_mesa.so.0 libGLX_mesa.so.0.0.0 libEGL_mesa.so.0 libEGL_mesa.so.0.0.0 libglapi.so.0 libglapi.so.0.0.0; do
        if [ -e "$lib/$f" ] || [ -L "$lib/$f" ]; then mv "$lib/$f" "$lib/runtime-mesa-20.3/"; fi
    done
    ln -s "$mesa/lib/libGLX_mesa.so.0" "$lib/libGLX_mesa.so.0"
    ln -s "$mesa/lib/libEGL_mesa.so.0" "$lib/libEGL_mesa.so.0"
    py closure "$r/usr/lib/macwl-mesa" "$mesa/lib/libGLX_mesa.so.0" "$mesa/lib/libEGL_mesa.so.0" "$mesa"/lib/libgallium-*.so "$mesa"/lib/dri/*.so
fi
# The rest goes into the root at every run (after it is built, which
# starts from nothing): what is here already is replaced.
ln -sfn "$python/bin/python3" "$r/usr/bin/python3"
# Vulkan drivers for arm64 programs, whose ICDs pressure-vessel finds in the
# provider (the root) and brings into the container, for arm64 Proton's
# DXVK and VKD3D-Proton: Mesa's Venus (the GPU, when run.sh is given
# STEAM_GPU=1; docs/gpu.md) and lavapipe (software, for without).
mkdir -p "$r/usr/share/vulkan/icd.d"
for icd in virtio lvp; do
    ln -sfn "$mesa/lib/libvulkan_$icd.so" "$r/usr/lib/aarch64-linux-gnu/libvulkan_$icd.so"
    sed 's|"library_path": "[^"]*/|"library_path": "/usr/lib/aarch64-linux-gnu/|' "$mesa/share/vulkan/icd.d/${icd}_icd.aarch64.json" > "$r/usr/share/vulkan/icd.d/${icd}_icd.aarch64.json"
    py closure "$r/usr/lib/macwl-mesa" "$mesa/lib/libvulkan_$icd.so"
done
# The library cache: nixpkgs' Mesa's newer dependencies first, then the
# runtime's (ldconfig keeps the first of a name).
mkdir -p "$r/etc/ld.so.conf.d"
echo /usr/lib/macwl-mesa > "$r/etc/ld.so.conf.d/00-macwl-mesa.conf"
py ldcache "$r/usr/lib/aarch64-linux-gnu/ld-linux-aarch64.so.1"
(cd "$S" && HOME=$S/home "$here/../../target/debug/macwl-run" --root "$r" "$glibc_bin/bin/ldconfig" -X -f /etc/ld.so.conf -C /etc/ld.so.cache)
# The CPU topology in sysfs, as Linux has it: arm64 Wine builds its SMBIOS
# processors from it, and so the registry's CentralProcessor keys, which
# FEX's ARM64EC layer reads the CPU's features from ("Couldn't detect CPU
# features" without). One package of single-thread cores, as many as the
# guest sees (macwl-run gives it every core).
ncpu=$(sysctl -n hw.ncpu)
cpu=$r/sys/devices/system/cpu
rm -rf "$cpu"
mkdir -p "$cpu"
for f in online present possible; do echo "0-$((ncpu - 1))" > "$cpu/$f"; done
i=0
while [ $i -lt $ncpu ]; do
    t=$cpu/cpu$i/topology
    mkdir -p "$t"
    echo 0 > "$t/physical_package_id"
    echo $i > "$t/core_id"
    echo $i > "$t/thread_siblings_list"
    echo $i > "$t/core_cpus_list"
    printf '%x\n' $((1 << i)) > "$t/thread_siblings"
    i=$((i + 1))
done
mkdir -p "$r/sys/devices/system/node/node0"
echo 0 > "$r/sys/devices/system/node/online"
echo "0-$((ncpu - 1))" > "$r/sys/devices/system/node/node0/cpulist"

# The x86 root Valve's FEX compatibility layer wants, and pressure-vessel's
# graphics provider for x86 programs (Valve's arm64 systems ship one at
# /usr/share/guestos/fex-mesa): Steam Linux Runtime 4.0's platform (an x86
# root), with nixpkgs' x86-64 glibc and Mesa copied in as files (the
# container has no /nix). Once Steam has installed Steam Linux Runtime 4.0
# (it does when it first installs a Windows game).
slr4=$steam/steamapps/common/SteamLinuxRuntime_4
fex=$S/root/usr/share/guestos/fex-mesa
if [ -d "$slr4" ] && [ ! -e "$fex/graphics_provider.json" ]; then
    xmesa=$(root mesa-x86_64 x86_64-linux.mesa.out)
    xglibc=$(nix-store -q --references "$xmesa" | grep -E -- '-glibc-[0-9.]+(-[0-9]+)?$' | head -1)
    platform=$(ls -d "$slr4"/steamrt*_platform_* | tail -1)
    rm -rf "$fex"
    py mtree "$platform/usr-mtree.txt.gz" "$platform/files" "$fex/usr"
    for d in bin sbin lib lib64; do ln -s usr/$d "$fex/$d"; done
    cp -R "$fex/usr/etc" "$fex/etc"
    xlib=$fex/usr/lib/x86_64-linux-gnu
    for f in $(ls "$xglibc/lib" | grep -E '\.so\.[0-9]+$|^ld-linux'); do
        rm -f "$xlib/$f"
        cp "$xglibc/lib/$f" "$xlib/$f"
        chmod 755 "$xlib/$f"
    done
    mkdir -p "$xlib/dri" "$fex/usr/share/vulkan/icd.d" "$fex/usr/share/glvnd/egl_vendor.d"
    for f in libGLX_mesa.so.0 libEGL_mesa.so.0 libvulkan_virtio.so libvulkan_lvp.so; do
        rm -f "$xlib/$f"
        cp -L "$xmesa/lib/$f" "$xlib/$f"
    done
    cp -L "$xmesa"/lib/libgallium-*.so "$xlib/"
    for f in "$xmesa"/lib/dri/*.so; do cp -L "$f" "$xlib/dri/"; done
    py closure --copy "$xlib" "$xmesa/lib/libGLX_mesa.so.0" "$xmesa/lib/libEGL_mesa.so.0" "$xmesa"/lib/libgallium-*.so "$xmesa/lib/libvulkan_virtio.so" "$xmesa/lib/libvulkan_lvp.so"
    # After the copies: nothing must replace the patched loader.
    py ldcache "$xlib/ld-linux-x86-64.so.2"
    for icd in virtio lvp; do
        sed "s|\"library_path\": \"[^\"]*/|\"library_path\": \"/usr/lib/x86_64-linux-gnu/|" "$xmesa/share/vulkan/icd.d/${icd}_icd.x86_64.json" > "$fex/usr/share/vulkan/icd.d/${icd}_icd.x86_64.json"
    done
    sed 's|"library_path" *: *"[^"]*"|"library_path" : "libEGL_mesa.so.0"|' "$xmesa/share/glvnd/egl_vendor.d/50_mesa.json" > "$fex/usr/share/glvnd/egl_vendor.d/50_mesa.json"
    printf '{\n  "graphics_provider_v0": {\n    "architectures": ["x86_64-linux-gnu", "i386-linux-gnu"]\n  }\n}\n' > "$fex/graphics_provider.json"
fi
# The shared-images Vulkan layer (gpu/sharedimages.c; docs/gpu.md, "Shared
# images") in the x86 root: pressure-vessel takes a graphics provider's
# implicit layers into a game's container. Rebuilt when its source changes.
layer=$fex/usr/lib/x86_64-linux-gnu/libVkLayer_MACWL_shared_images.so
src=$here/../../gpu/sharedimages.c
if [ -e "$fex/graphics_provider.json" ] && { [ ! -e "$layer" ] || [ "$src" -nt "$layer" ]; }; then
    xglibc=$(root glibc-x86_64 x86_64-linux.glibc.out)
    xglibc_dev=$(root glibc-x86_64-dev x86_64-linux.glibc.dev)
    vkh=$(root vulkan-headers aarch64-darwin.vulkan-headers)
    lld=$(root lld aarch64-darwin.llvmPackages.lld)
    o=$(mktemp -d)
    clang --target=x86_64-unknown-linux-gnu -O2 -fPIC -fvisibility=hidden -nostdinc -isystem "$xglibc_dev/include" \
        -isystem "$(clang -print-resource-dir)/include" -I "$vkh/include" -c "$src" -o "$o/sharedimages.o"
    "$lld/bin/ld.lld" -shared -soname libVkLayer_MACWL_shared_images.so -o "$o/layer.so" "$o/sharedimages.o" -L"$xglibc/lib" -lc
    mv "$o/layer.so" "$layer"
    rm -rf "$o"
    mkdir -p "$fex/usr/share/vulkan/implicit_layer.d"
    sed 's|"library_path": "[^"]*"|"library_path": "/usr/lib/x86_64-linux-gnu/libVkLayer_MACWL_shared_images.so"|' \
        "$here/../../gpu/sharedimages.json" > "$fex/usr/share/vulkan/implicit_layer.d/macwl_shared_images.json"
fi

# FFmpeg 4 for x86-64 Proton's video decoding (run.sh does it again at
# each start, for a Proton installed or updated since).
"$here/proton-ffmpeg.sh" "$S"

{
    echo '#!/bin/bash'
    echo "XW=$xwayland/bin/Xwayland XW_MESA=$mesa XRDB=$xrdb/bin/xrdb WM=$openbox/bin/.openbox-wrapped CURSORS=$cursors/share/icons"
    tail -n +2 "$here/guest.sh"
} > "$S/home/bin/steam-guest.sh"
chmod +x "$S/home/bin/steam-guest.sh"
cp "$here/openbox.xml" "$S/home/bin/openbox.xml"
echo "Steam is set up in $S; scripts/steam/run.sh starts it."
