#!/bin/sh
# Run Steam (set up by scripts/steam/setup.sh) in macwl-shell, full screen:
#
#   scripts/steam/run.sh [STEAM ARGS...]
#
# Cmd+Q quits the shell, and Steam with it. For tests and screenshots,
# STEAM_HEADLESS=DIR runs it against the headless compositor instead
# (frames dumped in DIR, which must be short: the Wayland socket's path must
# fit sun_path; a new or empty directory, or an earlier run's, emptied at
# each start), and STEAM_SECONDS=N stops it after N seconds.
# STEAM_GPU=1 gives the guest the GPU (Venus, docs/gpu.md: gpu/build.sh
# builds the Mac side first; Xwayland draws with glamor then, and a Vulkan
# client presents through DRI3), STEAM_RELEASE=1 a release macwl-run (a debug
# one is several times slower in system-call-heavy code, as games are).
# STEAM_UI_GPU=1 (with STEAM_GPU) draws Steam's own UI on the GPU too (its
# web helper: docs/steam.md, "Steam's UI on the GPU"), not with llvmpipe.
# STEAM_BIN=PATH runs that macwl-run (signed) instead of building one: a
# copy set aside for comparisons while the tree changes. STEAM_VK_ICD=JSON
# gives the render server that Vulkan ICD instead of gpu/build.sh's
# KosmicKrisp (a build of your own, docs/gpu.md).
# Run it under `caffeinate -d` when unattended (docs/steam.md).
set -eu
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
S=${MACWL_STEAM:-$HOME/Documents/macwayland-steam}
[ -x "$S/home/bin/steam-guest.sh" ] || { echo "run scripts/steam/setup.sh first" >&2; exit 1; }
# FFmpeg 4 for a Proton Steam installed or updated since (nothing to do
# when each has it). Steam starts without it (offline, say): only a game's
# videos need it.
"$here/proton-ffmpeg.sh" "$S" || echo "run: no FFmpeg 4 for Proton this time (a game's videos may stay empty)" >&2
# The compositor's runtime directory (its socket and logs, a headless one's
# frames), made afresh at each start. STEAM_HEADLESS's (made absolute here:
# it is used from other directories) is emptied only when an earlier run
# made it; another one, not empty, is left alone.
if [ -n "${STEAM_HEADLESS:-}" ]; then
    case $STEAM_HEADLESS in /*) dir=$STEAM_HEADLESS ;; *) dir=$PWD/$STEAM_HEADLESS ;; esac
    if [ -e "$dir" ] || [ -L "$dir" ]; then
        if [ -L "$dir" ] || [ ! -d "$dir" ] || { [ ! -e "$dir/.macwl-steam" ] && [ -n "$(ls -A "$dir")" ]; }; then
            echo "STEAM_HEADLESS=$STEAM_HEADLESS: not an empty directory nor an earlier run's" >&2
            exit 1
        fi
    fi
else
    dir=/tmp/macwl-steam-$(id -u)
fi
cd "$root"
if [ -n "${STEAM_HEADLESS:-}" ]; then compositor=macwl-compositor; else compositor=macwl-shell; fi
if [ -n "${STEAM_RELEASE:-}" ]; then profile=release; else profile=debug; fi
run_bin=${STEAM_BIN:-$root/target/$profile/macwl-run}
if [ -z "${STEAM_BIN:-}" ]; then
    cargo build -q --profile $([ $profile = debug ] && echo dev || echo release) -p macwl-runtime
    scripts/sign-hv.sh "$run_bin" >/dev/null 2>&1
fi
cargo build -q --release -p $compositor
if [ -n "${STEAM_GPU:-}" ]; then
    gpu_env=$(gpu/build.sh)
    eval "$gpu_env"
    # D3D's float rules in shaders (KosmicKrisp, gpu/kosmickrisp-macwl/0004):
    # right for Proton's D3D games, not for every GPU client, so here only.
    export MESA_KK_D3D_FLOAT=${MESA_KK_D3D_FLOAT-1}
    # Graphics pipeline libraries (gpu/kosmickrisp-gpl/): DXVK compiles a
    # new pipeline's shaders on its own threads ahead of the draw, and
    # links them when it's drawn, not a whole pipeline then (a new effect
    # in a game a short hitch, not a freeze). MESA_KK_GPL=0 for without.
    export MESA_KK_GPL=${MESA_KK_GPL-1}
    # A KosmicKrisp of your own (its ICD's JSON), to try a change to it
    # without a Nix build.
    [ -n "${STEAM_VK_ICD:-}" ] && export VK_ICD_FILENAMES=$STEAM_VK_ICD
    # Xwayland on the GPU too (glamor): DRI3 for Vulkan's X11 presents.
    export MACWL_ENV_XW_GLAMOR=${MACWL_ENV_XW_GLAMOR-1}
    if [ -n "${STEAM_UI_GPU:-}" ]; then export MACWL_ENV_STEAM_UI_GPU=1; fi
fi

rm -rf "$dir"
mkdir -p "$dir"
chmod 700 "$dir"
touch "$dir/.macwl-steam"
# STEAM_NOTCH=1: the whole screen, the notch's band too (macwl-shell's
# MACWL_NOTCH: a borderless window, the menu bar and Dock hidden).
[ -n "${STEAM_NOTCH:-}" ] && export MACWL_NOTCH=1
if [ $compositor = macwl-compositor ]; then
    (cd "$dir" && XDG_RUNTIME_DIR=$dir exec "$root/target/release/$compositor" > "$dir/compositor.log" 2>&1) &
else
    XDG_RUNTIME_DIR=$dir target/release/$compositor > "$dir/shell.log" 2>&1 &
fi
shell=$!
trap 'kill $shell 2>/dev/null' EXIT
while [ ! -S "$dir/wayland-mac" ]; do
    kill -0 $shell 2>/dev/null || { echo "the compositor didn't start" >&2; exit 1; }
    sleep 0.05
done

# Sound: a PulseAudio server on the Mac (pulseaudio-mac.nix), playing
# through CoreAudio, at $XDG_RUNTIME_DIR/pulse/native, where the guest's
# clients look (Steam's, Wine's winepulse; pressure-vessel passes it into a
# game's container). No shared memory: the guest's and the Mac's aren't
# the same. Not headless (STEAM_AUDIO=1 to have it there), nor with
# STEAM_NO_AUDIO=1.
pulse=
if [ -z "${STEAM_NO_AUDIO:-}" ] && { [ -z "${STEAM_HEADLESS:-}" ] || [ -n "${STEAM_AUDIO:-}" ]; }; then
    [ -x "$S/roots/pulseaudio-mac/bin/pulseaudio" ] || nix build --impure --out-link "$S/roots/pulseaudio-mac" -f "$here/pulseaudio-mac.nix" >&2
    mkdir -p "$dir/pulse" "$S/pulse-state"
    HOME=$S/pulse-state PULSE_STATE_PATH=$S/pulse-state PULSE_RUNTIME_PATH=$dir/pulse \
        "$S/roots/pulseaudio-mac/bin/pulseaudio" -n --daemonize=no --exit-idle-time=-1 --disable-shm=yes --use-pid-file=no \
        -L module-coreaudio-detect -L "module-native-protocol-unix socket=$dir/pulse/native auth-anonymous=1" \
        -L module-always-sink > "$dir/pulse.log" 2>&1 &
    pulse=$!
    trap 'kill $shell $pulse 2>/dev/null' EXIT
    export MACWL_ENV_PULSE_SERVER=unix:$dir/pulse/native
fi

# The guest's HOME is Steam's own; LD_LIBRARY_PATH reaches the runtime's
# libraries (nixpkgs' glibc has no ld.so.cache to find them by).
export XDG_RUNTIME_DIR=$dir WAYLAND_DISPLAY=wayland-mac HOME=$S/home
export MACWL_ENV_LD_LIBRARY_PATH=/usr/lib/aarch64-linux-gnu:/usr/lib
# The shell's scale (2 on a Retina screen; STEAM_SCALE to say otherwise).
if [ -n "${STEAM_HEADLESS:-}" ]; then
    # (STEAM_XWAYLAND_GEOMETRY=-fullscreen: as on screen, a game's mode scaled
    # to the screen by a viewport.)
    export MACWL_ENV_XWAYLAND_GEOMETRY="${STEAM_XWAYLAND_GEOMETRY:--geometry 1920x1200}"
elif [ -n "${STEAM_SCREEN:-}" ]; then
    # STEAM_SCREEN=WxH: an X screen that big, stretched over the display (a
    # viewport). A game filling it reaches the screen without a copy into a
    # bigger one (Deadlock's menu at 1920x1200 borderless: p99 23 -> 16.5
    # ms, 1% low 42 -> 55 fps, and it fills the display); Steam's UI, drawn
    # at that size, looks softer.
    export MACWL_ENV_XWAYLAND_GEOMETRY="-fullscreen -geometry $STEAM_SCREEN"
    export MACWL_ENV_STEAM_SCALE=${STEAM_SCALE:-1}
else
    export MACWL_ENV_STEAM_SCALE=${STEAM_SCALE:-2}
fi
if [ -z "${STEAM_HEADLESS:-}" ]; then
    # Rootful Xwayland's display modes at the screen's refresh, not its
    # fixed 60 Hz, where games cap their frame rate: a copy of it patched
    # (xwayland-hz.py), made once for each Xwayland and refresh.
    hz=$(osascript -l JavaScript -e 'ObjC.import("AppKit"); $.NSScreen.mainScreen.maximumFramesPerSecond' 2>/dev/null || echo 60)
    xw=$(sed -n '2s/^XW=\([^ ]*\) .*/\1/p' "$S/home/bin/steam-guest.sh")
    if [ "${hz:-60}" != 60 ] && [ -x "$xw" ]; then
        patched="$S/home/bin/Xwayland-$(basename "$(dirname "$(dirname "$xw")")" | cut -c1-12)-${hz}hz"
        # (macOS's own Python: a version manager's python3 may not run here.)
        [ -x "$patched" ] || { /usr/bin/python3 -I "$here/xwayland-hz.py" "$xw" "$hz" "$patched" && chmod +x "$patched"; } \
            || { rm -f "$patched"; echo "Xwayland's modes stay at 60 Hz" >&2; }
        [ -x "$patched" ] && export MACWL_ENV_XW_HZ=$patched
    fi
fi
cd "$S/home"
"$run_bin" --root "$S/root" /bin/bash "$S/home/bin/steam-guest.sh" "$@" > "$dir/steam.out" 2> "$dir/steam.err" &
app=$!
trap 'kill $app $shell $pulse 2>/dev/null' EXIT
if [ -n "${STEAM_SECONDS:-}" ]; then
    ( sleep "$STEAM_SECONDS"; kill $app 2>/dev/null; sleep 2; kill -9 $app 2>/dev/null ) &
fi
# Steam ends with the shell (Cmd+Q), the shell with Steam.
while kill -0 $app 2>/dev/null && kill -0 $shell 2>/dev/null; do sleep 1; done
