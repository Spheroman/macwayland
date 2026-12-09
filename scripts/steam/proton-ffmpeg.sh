#!/bin/sh
# FFmpeg 4 for x86-64 Proton's GStreamer (docs/steam.md, "Videos"): run by
# setup.sh and, cheaply, by run.sh at each start, so a Proton that Steam
# installs or updates gets it too.
#
# Proton decodes a Windows game's videos (Media Foundation, as Unreal's
# player uses) with GStreamer, and its only H.264 decoder is the libav
# plugin, which needs FFmpeg 4 (libavcodec.so.58 ...). Valve builds FFmpeg
# only to compile that plugin and doesn't ship it, so the plugin can't load
# ("libavfilter.so.7: cannot open shared object file") and the videos stay
# empty: a game whose characters are videos showed none.
#
# nixpkgs' x86-64 FFmpeg 4 (from the binary cache) goes into each Proton's
# files/lib/x86_64-linux-gnu/macwl-ffmpeg/, with what it needs, as files
# (the container has no /nix), each one's RUNPATH made $ORIGIN so they find
# one another there and not Proton's own, and named "mwl..." (but the four
# the plugin needs), so that one the process holds already under the same
# name, older, isn't taken for ours (libass needs a newer fontconfig than
# Wine's: "undefined symbol: FcConfigSetDefaultSubstitute"). The four are
# linked into files/lib/x86_64-linux-gnu, which Proton puts first on
# LD_LIBRARY_PATH. Their glibc is the graphics provider's (setup.sh), the
# same 2.44. GStreamer's registry (in each game's prefix) remembers the
# plugin failed, so it is cleared, to be rebuilt at the next start.
#
#   proton-ffmpeg.sh STEAM_ROOT   (the macwl-steam directory)
set -eu
S=$1
here=$(cd "$(dirname "$0")" && pwd)
common=$S/home/.local/share/Steam/steamapps/common
version=ffmpeg-headless-4.4.8-2
lib=
for proton in "$common"/*/; do
    x=$proton/files/lib/x86_64-linux-gnu
    [ -e "$x/gstreamer-1.0/libgstlibav.so" ] || continue
    [ -e "$x/macwl-ffmpeg/.$version" ] && continue
    if [ -z "$lib" ]; then
        for l in "$S/roots/ffmpeg4-x86_64" "$S/roots/ffmpeg4-x86_64"-*; do
            [ -e "$l" ] && lib=$(readlink "$l")
        done
        if [ -z "$lib" ]; then
            nix build --max-jobs 0 --out-link "$S/roots/ffmpeg4-x86_64" "nixpkgs#legacyPackages.x86_64-linux.ffmpeg_4-headless.lib" >&2
            for l in "$S/roots/ffmpeg4-x86_64" "$S/roots/ffmpeg4-x86_64"-*; do
                [ -e "$l" ] && lib=$(readlink "$l")
            done
        fi
    fi
    d=$x/macwl-ffmpeg
    rm -rf "$d"
    mkdir -p "$d"
    for f in libavcodec.so.58 libavformat.so.58 libavfilter.so.7 libavutil.so.56 libswresample.so.3 libswscale.so.5 libpostproc.so.55; do
        cp -L "$lib/lib/$f" "$d/$f"
        chmod 755 "$d/$f"
    done
    python3 -I "$here/steamroot.py" closure --copy "$d" "$d"/*.so.* >&2
    # The container's C++ runtime is the same (GCC 16, the provider's), and
    # a second one in the process would be trouble.
    rm -f "$d/libstdc++.so.6" "$d/libgcc_s.so.1"
    python3 -I "$here/steamroot.py" runpath '$ORIGIN/macwl-ffmpeg:$ORIGIN' "$d"/*.so*
    python3 -I "$here/steamroot.py" private "$d" libavcodec.so.58 libavformat.so.58 libavfilter.so.7 libavutil.so.56 >&2
    for f in libavcodec.so.58 libavformat.so.58 libavfilter.so.7 libavutil.so.56; do
        ln -sfn "macwl-ffmpeg/$f" "$x/$f"
    done
    rm -f "$S"/home/.local/share/Steam/steamapps/compatdata/*/gstreamer-1.0/registry.*.bin
    touch "$d/.$version"
    echo "proton-ffmpeg: FFmpeg 4 for ${proton%/}" >&2
done
