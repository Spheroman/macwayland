#!/bin/sh
# Steam (set up by scripts/steam/setup.sh) in the KDE session
# (scripts/kde/run.sh), as one of its programs (docs/kde.md, "Steam"):
#
#   scripts/kde/steam.sh [STEAM ARGS...]
#
# From a Mac terminal, from Konsole, or from Plasma's launcher (run.sh adds
# Steam to it once Steam is set up). Steam keeps its own root, the Steam
# Runtime's (docs/steam.md): it joins the session's host with that root,
# and its windows go to KWin's Xwayland, KWin managing them; no Xwayland
# or window manager of its own. Its sound goes to a PulseAudio server on
# the Mac (as scripts/steam/run.sh's), started here if there's none.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
# Started from the session, HOME is the guest's: the Mac user's own here.
user_home=$(eval echo "~$(id -un)")
S=${MACWL_STEAM:-$user_home/Documents/macwayland-steam}
dir=/tmp/macwl-kde-$(id -u)
[ -S "$dir/wayland-kde" ] && [ -S "$dir/macwl-host" ] || { echo "no KDE session: start scripts/kde/run.sh first" >&2; exit 1; }
[ -f "$S/home/bin/steam-guest.sh" ] || { echo "run scripts/steam/setup.sh first" >&2; exit 1; }
run=$root/target/release/macwl-run
# The GPU, as run.sh has it: a client builds its guest's environment from
# its own (Zink's MESA_LOADER_DRIVER_OVERRIDE among it), though the GPU
# itself is the host's.
gpu_env=$(cd "$root" && gpu/build.sh)
eval "$gpu_env"

# The guest script: setup.sh's copy's Nix paths (its first two lines),
# the repo's guest.sh for the rest.
{ sed -n 1,2p "$S/home/bin/steam-guest.sh"; tail -n +2 "$root/scripts/steam/guest.sh"; } > "$S/home/bin/steam-kde.sh"
chmod +x "$S/home/bin/steam-kde.sh"
# FFmpeg 4 for Proton (nothing to do once each has it).
"$root/scripts/steam/proton-ffmpeg.sh" "$S" >/dev/null 2>&1 || true

# Sound: one PulseAudio server for the session, at $dir/pulse/native.
pulse=
if [ -z "${STEAM_NO_AUDIO:-}" ] && [ ! -S "$dir/pulse/native" ]; then
    [ -x "$S/roots/pulseaudio-mac/bin/pulseaudio" ] || nix build --impure --out-link "$S/roots/pulseaudio-mac" -f "$root/scripts/steam/pulseaudio-mac.nix" >&2
    mkdir -p "$dir/pulse" "$S/pulse-state"
    HOME=$S/pulse-state PULSE_STATE_PATH=$S/pulse-state PULSE_RUNTIME_PATH=$dir/pulse \
        "$S/roots/pulseaudio-mac/bin/pulseaudio" -n --daemonize=no --exit-idle-time=-1 --disable-shm=yes --use-pid-file=no \
        -L module-coreaudio-detect -L "module-native-protocol-unix socket=$dir/pulse/native auth-anonymous=1" \
        -L module-always-sink > "$dir/pulse.log" 2>&1 &
    pulse=$!
    trap 'kill $pulse 2>/dev/null' EXIT
fi
[ -z "${STEAM_NO_AUDIO:-}" ] && export MACWL_ENV_PULSE_SERVER=unix:$dir/pulse/native

# The session's host and compositor (KWin), Steam's own HOME, and the
# runtime's libraries (nixpkgs' glibc has no ld.so.cache to find them by).
export XDG_RUNTIME_DIR=$dir WAYLAND_DISPLAY=wayland-kde MACWL_HOST=$dir/macwl-host HOME=$S/home
export MACWL_ENV_LD_LIBRARY_PATH=/usr/lib/aarch64-linux-gnu:/usr/lib
# KWin's Xwayland (the display run.sh saw it take), in the screen's pixels
# (X clients scale themselves, by Xft.dpi: the screen's scale).
scale=${STEAM_SCALE:-$(osascript -l JavaScript -e 'ObjC.import("AppKit"); $.NSScreen.mainScreen.backingScaleFactor' 2>/dev/null || echo 2)}
xdisplay=${STEAM_XDISPLAY:-$(cat "$dir/xdisplay" 2>/dev/null || echo 0)}
export MACWL_ENV_X_RUNNING=1 MACWL_ENV_XDISPLAY=$xdisplay MACWL_ENV_STEAM_SCALE=$scale
# Steam's UI on the GPU (the session's on: Zink on Venus through KWin's
# Xwayland's DRI3; docs/steam.md, "Steam's UI on the GPU"): llvmpipe
# took ~9 cores to scroll. STEAM_UI_SOFTWARE=1 for llvmpipe.
[ -z "${STEAM_UI_SOFTWARE:-}" ] && export MACWL_ENV_STEAM_UI_GPU=1 MACWL_ENV_XW_GLAMOR=1
cd "$S/home"
"$run" --root "$S/root" /bin/bash "$S/home/bin/steam-kde.sh" "$@" > "$dir/steam.out" 2> "$dir/steam.err"
