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

# From nixpkgs (aarch64-linux, from the binary cache): Xwayland, Mesa, xrdb,
# and Python for Valve's FEX compatibility layer (a Python script, which
# on other systems runs with the host's).
root() {
    # (Nix names a non-default output's link LINK-OUTPUT.)
    for l in "$S/roots/$1" "$S/roots/$1"-*; do
        if [ -e "$l" ]; then readlink "$l"; return; fi
    done
    nix build --max-jobs 0 --out-link "$S/roots/$1" "nixpkgs#legacyPackages.aarch64-linux.$2" >&2
    for l in "$S/roots/$1" "$S/roots/$1"-*; do
        if [ -e "$l" ]; then readlink "$l"; return; fi
    done
}
xwayland=$(root xwayland xwayland)
mesa=$(root mesa mesa.out)
xrdb=$(root xrdb xorg.xrdb)
python=$(root python3 python3)
glibc_bin=$(root glibc glibc.bin)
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
ln -sfn "$python/bin/python3" "$S/root/usr/bin/python3"
# The library cache: nixpkgs' Mesa's newer dependencies first, then the
# runtime's (ldconfig keeps the first of a name).
echo /usr/lib/macwl-mesa > "$S/root/etc/ld.so.conf.d/00-macwl-mesa.conf"
py ldcache "$S/root/usr/lib/aarch64-linux-gnu/ld-linux-aarch64.so.1"
(cd "$S" && HOME=$S/home "$here/../../target/debug/macwl-run" --root "$S/root" "$glibc_bin/bin/ldconfig" -X -f /etc/ld.so.conf -C /etc/ld.so.cache)
# Where Steam looks for its arm64 launch wrapper (steam-launch-wrapper) when
# it starts a game.
ln -sfn "$steam/linuxarm64" "$S/home/.steam/sdkarm64"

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

{
    echo '#!/bin/bash'
    echo "XW=$xwayland/bin/Xwayland XW_MESA=$mesa XRDB=$xrdb/bin/xrdb"
    tail -n +2 "$here/guest.sh"
} > "$S/home/bin/steam-guest.sh"
chmod +x "$S/home/bin/steam-guest.sh"
echo "Steam is set up in $S; scripts/steam/run.sh starts it."
