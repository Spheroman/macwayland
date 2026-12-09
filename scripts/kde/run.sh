#!/bin/sh
# KDE Plasma in macwl-shell, full screen (docs/kde.md):
#
#   scripts/kde/run.sh [PROGRAM...]
#
# KWin runs nested, as one window of macwl's compositor (its Wayland
# backend), compositing on the GPU (Zink on Venus: KWin 6's nested backend
# has no software path), and Plasma's shell runs in it. PROGRAMs (each one
# command line) start in the session too.
#
# Cmd+Q quits the shell, and the session with it. For tests and screenshots,
# KDE_HEADLESS=DIR runs it against the headless compositor instead (frames
# dumped in DIR, which must be short: the Wayland socket's path must fit
# sun_path; a new or empty directory, or an earlier run's, emptied at each
# start), and KDE_SECONDS=N stops it after N seconds. Run it under
# `caffeinate -d` when unattended.
#
# Everything the session keeps lives in $MACWL_KDE (default
# ~/Documents/macwayland-kde): `profile`, the programs (profile.nix, built
# once, a Nix GC root), and `home`, the guest's $HOME (KDE's settings).
set -eu
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
K=${MACWL_KDE:-$HOME/Documents/macwayland-kde}
mkdir -p "$K/home"
if [ ! -e "$K/profile" ] || [ "$here/profile.nix" -nt "$K/profile" ]; then
    nix build --impure --max-jobs 4 -f "$here/profile.nix" -o "$K/profile" >&2
fi
P=$(cd "$K/profile" && pwd -P)

if [ -n "${KDE_HEADLESS:-}" ]; then
    case $KDE_HEADLESS in /*) dir=$KDE_HEADLESS ;; *) dir=$PWD/$KDE_HEADLESS ;; esac
    if [ -e "$dir" ] || [ -L "$dir" ]; then
        if [ -L "$dir" ] || [ ! -d "$dir" ] || { [ ! -e "$dir/.macwl-kde" ] && [ -n "$(ls -A "$dir")" ]; }; then
            echo "KDE_HEADLESS=$KDE_HEADLESS: not an empty directory nor an earlier run's" >&2
            exit 1
        fi
    fi
    compositor=macwl-compositor
else
    dir=/tmp/macwl-kde-$(id -u)
    compositor=macwl-shell
fi
cd "$root"
cargo build -q --release -p macwl-runtime -p $compositor
scripts/sign-hv.sh target/release/macwl-run >/dev/null 2>&1
run=$root/target/release/macwl-run
# The GPU's Mac side (virglrenderer and KosmicKrisp: docs/gpu.md).
gpu_env=$(gpu/build.sh)
eval "$gpu_env"

rm -rf "$dir"
mkdir -p "$dir"
chmod 700 "$dir"
touch "$dir/.macwl-kde"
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
export XDG_RUNTIME_DIR=$dir WAYLAND_DISPLAY=wayland-mac

# One host for the session (docs/processes.md): everything below joins it.
export MACWL_HOST=$dir/macwl-host
# Mac programs are the host's to start (docs/processes.md): a Linux shell
# in Konsole runs the Mac's (open, pbcopy, git, ...) as they are.
MACWL_MAC_PROGRAMS=1 "$run" --serve "$MACWL_HOST" </dev/null > "$dir/host.log" 2>&1 &
host=$!
trap 'kill $shell $host 2>/dev/null' EXIT
while [ ! -S "$MACWL_HOST" ]; do
    kill -0 $host 2>/dev/null || { echo "the host didn't start" >&2; exit 1; }
    sleep 0.05
done

# What NixOS's Plasma session would have set: the profile's programs, Qt
# plugins and QML modules, data (D-Bus services, icons, Plasma's packages)
# and configuration.
export MACWL_ENV_HOME=$K/home \
    MACWL_ENV_PATH=$P/bin:$PATH \
    MACWL_ENV_SHELL=$P/bin/bash \
    MACWL_ENV_XDG_DATA_DIRS=$P/share \
    MACWL_ENV_XDG_CONFIG_DIRS=$P/etc/xdg \
    MACWL_ENV_QT_PLUGIN_PATH=$P/lib/qt-6/plugins \
    MACWL_ENV_QML2_IMPORT_PATH=$P/lib/qt-6/qml \
    MACWL_ENV_XKB_CONFIG_ROOT=$P/share/X11/xkb \
    MACWL_ENV_XDG_CURRENT_DESKTOP=KDE \
    MACWL_ENV_XDG_SESSION_DESKTOP=KDE \
    MACWL_ENV_XDG_SESSION_TYPE=wayland \
    MACWL_ENV_DESKTOP_SESSION=plasma \
    MACWL_ENV_KDE_FULL_SESSION=true \
    MACWL_ENV_KDE_SESSION_VERSION=6
# Qt logs to the journal when there's one to find; here, to stderr.
export MACWL_ENV_QT_FORCE_STDERR_LOGGING=1
# The guests' Mesa (Venus, Zink on it: macwl-run picks Zink for Mesa's
# loader when the GPU is on).
export MACWL_ENV_VK_ICD_FILENAMES=$P/share/vulkan/icd.d/virtio_icd.aarch64.json \
    MACWL_ENV___EGL_VENDOR_LIBRARY_FILENAMES=$P/share/glvnd/egl_vendor.d/50_mesa.json \
    MACWL_ENV_GBM_BACKENDS_PATH=$P/lib/gbm
# libusbmuxd (Solid's iPhone backend) would find the Mac's own usbmuxd and
# reconnect to it in a loop: a socket that isn't there, which it waits for.
export MACWL_ENV_USBMUXD_SOCKET_ADDRESS=UNIX:$dir/usbmuxd
# The profile's programs first, then the Mac's (PATH, above). Bash would
# read the Mac's /etc/bashrc, which (nix-darwin's) puts the Mac's PATH
# first again, and its XDG directories.
export MACWL_ENV_NOSYSBASHRC=1
# KWin finds render nodes through udev, which isn't here.
export MACWL_ENV_KWIN_RENDER_NODES=/dev/dri/renderD128

# The session bus. Its services (kactivitymanagerd, kded, ...) are
# Plasma's clients, so they get KWin's display, not the host's.
MACWL_ENV_WAYLAND_DISPLAY=wayland-kde "$run" "$P/bin/dbus-daemon" --config-file="$P/share/dbus-1/session.conf" \
    --address="unix:path=$dir/bus" --nofork > "$dir/dbus.log" 2>&1 &
bus=$!
trap 'kill $shell $bus $host 2>/dev/null' EXIT
while [ ! -S "$dir/bus" ]; do
    kill -0 $bus 2>/dev/null || { echo "the session bus didn't start" >&2; exit 1; }
    sleep 0.05
done
export DBUS_SESSION_BUS_ADDRESS=unix:path=$dir/bus

# KWin, a client of the host's compositor (WAYLAND_DISPLAY=wayland-mac: its
# Wayland backend) and the server of the session's (wayland-kde). It starts
# the programs it's given once it's ready.
# KWin draws at the screen's scale (2 on a Retina display: its every
# pixel), which the compositor tells it (wp_fractional_scale); --scale is
# only what it starts with. Its own output setting ("Scale" in System
# Settings or kscreen-doctor) changes nothing in a nested KWin.
# --xwayland: X11 programs too (KWin starts Xwayland, the profile's).
if [ -n "${KDE_HEADLESS:-}" ]; then
    scale=1
else
    scale=$(osascript -l JavaScript -e 'ObjC.import("AppKit"); $.NSScreen.mainScreen.backingScaleFactor' 2>/dev/null || echo 2)
fi
# The screen locker can't check a password: Linux PAM reads the Mac's
# /etc/pam.d, which has no `kde` service, and its `other` is pam_deny. So
# no locking by itself, and a lock (Meta+L) needs no password: any key or
# move ends it. Set at each start, the locker's other settings kept.
/usr/bin/python3 -I - "$K/home/.config/kscreenlockerrc" <<'PY'
import os, re, sys
path = sys.argv[1]
want = {"Autolock": "false", "LockOnResume": "false", "RequirePassword": "false"}
try:
    lines = open(path).read().splitlines()
except OSError:
    lines = []
out, group, done = [], None, set()
for line in lines:
    m = re.match(r"\[(.*)\]$", line.strip())
    if m:
        if group == "Daemon":
            out += [f"{k}={v}" for k, v in want.items() if k not in done]
            done |= set(want)
        group = m.group(1)
    elif group == "Daemon" and line.split("=", 1)[0] in want:
        key = line.split("=", 1)[0]
        line = f"{key}={want[key]}"
        done.add(key)
    out.append(line)
if group == "Daemon":
    out += [f"{k}={v}" for k, v in want.items() if k not in done]
    done |= set(want)
if len(done) < len(want):
    out += ["", "[Daemon]"] + [f"{k}={v}" for k, v in want.items()]
os.makedirs(os.path.dirname(path), exist_ok=True)
open(path, "w").write("\n".join(out).strip("\n") + "\n")
PY
# Steam in Plasma's launcher, once scripts/steam/setup.sh has set it up:
# scripts/kde/steam.sh, a Mac program, as the session starts them.
S=${MACWL_STEAM:-$HOME/Documents/macwayland-steam}
apps=$K/home/.local/share/applications
if [ -f "$S/home/bin/steam-guest.sh" ]; then
    mkdir -p "$apps"
    cat > "$apps/macwl-steam.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=Steam
Comment=Valve's arm64 Steam, in its own root (scripts/kde/steam.sh)
Exec=$here/steam.sh
Icon=$S/home/.local/share/Steam/public/steam_tray_posix.png
Categories=Game;
EOF
else
    rm -f "$apps/macwl-steam.desktop"
fi
# Plasma, and the programs given: each argument one command line
# (`run.sh konsole "foot -e htop"`).
set -- "$P/bin/plasmashell" "$@"
# A session that didn't end cleanly leaves its X display's lock and socket
# in /tmp, and KWin skips a locked display whose pid is alive: the lock's
# pid is a guest pid, KWin's own (every session's KWin is 100001), so it
# always is. A display no server answers on is a dead one: freed.
for lock in /tmp/.X[0-9]*-lock; do
    [ -e "$lock" ] || continue
    n=${lock#/tmp/.X}; n=${n%-lock}
    /usr/bin/python3 -I -c 'import socket, sys
s = socket.socket(socket.AF_UNIX)
try: s.connect(sys.argv[1])
except OSError: sys.exit(1)' "/tmp/.X11-unix/X$n" 2>/dev/null || rm -f "$lock" "/tmp/.X11-unix/X$n"
done
# Which display KWin takes (the lowest of its new locks: it takes two), for
# scripts/kde/steam.sh.
xbefore=" $(echo /tmp/.X[0-9]*-lock) "
(
    for _ in $(seq 120); do
        new=
        for lock in /tmp/.X[0-9]*-lock; do
            case $xbefore in *" $lock "*) continue ;; esac
            [ -e "$lock" ] || continue
            n=${lock#/tmp/.X}; n=${n%-lock}
            if [ -z "$new" ] || [ "$n" -lt "$new" ]; then new=$n; fi
        done
        if [ -n "$new" ]; then echo "$new" > "$dir/xdisplay"; exit; fi
        sleep 0.5
    done
) &
"$run" "$P/bin/kwin_wayland" --socket wayland-kde --scale "$scale" --xwayland "$@" > "$dir/kwin.log" 2>&1 &
app=$!
trap 'kill $app $shell $bus $host 2>/dev/null' EXIT
if [ -n "${KDE_SECONDS:-}" ]; then
    if [ -n "${KDE_HEADLESS:-}" ]; then
        # The last frame, for a look at the end.
        ( sleep $((KDE_SECONDS > 3 ? KDE_SECONDS - 3 : 0)); touch "$dir/frame-last.want" ) &
    fi
    ( sleep "$KDE_SECONDS"; kill $app 2>/dev/null; sleep 2; kill -9 $app 2>/dev/null ) &
fi
wait $app || true
