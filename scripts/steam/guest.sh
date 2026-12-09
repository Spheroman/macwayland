#!/bin/bash
# Inside the guest (the Steam Runtime root, docs/steam.md): rootful Xwayland
# on display :5 as a window of the compositor, then Steam. Copied to
# $HOME/bin by scripts/steam/setup.sh; scripts/steam/run.sh starts it.
#
#   XW, XW_MESA, XRDB    Xwayland, the Mesa it draws GLX with, xrdb (nixpkgs')
#   WM                   a window manager for the X display (nixpkgs'
#                        openbox's binary, not its script, which needs
#                        nixpkgs' bash; openbox.xml next to this script)
#   STEAM_NO_WM=1        none: windows keep the size they ask for
#   CURSORS              cursor themes (nixpkgs' vanilla-dmz): without one,
#                        X's own cursors, 16 pixels in a 2x screen's pixels
#   XWAYLAND_GEOMETRY    "-geometry WxH" (default: -hidpi, the window's
#                        size in the screen's pixels: the screen, as the
#                        compositor fills it; not -fullscreen, which with
#                        wp_viewporter keeps the X screen at its -geometry,
#                        640x480 without one, and scales it to the output)
#   STEAM_SCALE          the UI's scale (default 1; run.sh gives the
#                        shell's), as Xft.dpi = 96 x scale
#   STEAM_DIRECT=1       run steamrtarm64/steam itself, not steam.sh
#   GUEST_PS=FILE        every 30 s, append the guest's processes to FILE
#   GUEST_COMMAND=PATH   run PATH (a script in the guest) instead of Steam,
#                        with the same display (to try a game's launch
#                        chain outside Steam, docs/steam.md)
#   XW_GLAMOR=1          Xwayland with glamor, on the GPU (Zink on Venus:
#                        run.sh's STEAM_GPU=1), and so DRI3 for Vulkan's
#                        X11 presents
#   STEAM_UI_GPU=1       with XW_GLAMOR, Steam's own GL on the GPU too (Zink
#                        on Venus): its web helper's UI (run.sh's
#                        STEAM_UI_GPU=1); else llvmpipe
#   X_RUNNING=1          XDISPLAY is an X server already there, with its own
#                        window manager (KWin's Xwayland, scripts/kde/steam.sh):
#                        no Xwayland nor openbox of our own
# XDISPLAY: the display number (default 5; another for a second session).
X=${XDISPLAY:-5}
if [ -z "${X_RUNNING:-}" ]; then
rm -f /tmp/.X$X-lock
# Xwayland is a Nix program: its own libraries, not the runtime's. -shm: no
# glamor; GLX then comes from Mesa's software driver, which needs
# LIBGL_DRIVERS_PATH. With glamor, its EGL and GBM are nixpkgs' Mesa's,
# Zink on Venus (what NixOS's /run/opengl-driver would give it).
# Its modes at the screen's refresh (run.sh's patched copy), if there's one.
[ -n "${XW_HZ:-}" ] && XW=$XW_HZ
if [ -n "${XW_GLAMOR:-}" ]; then
    LD_LIBRARY_PATH= LIBGL_DRIVERS_PATH=$XW_MESA/lib/dri MESA_LOADER_DRIVER_OVERRIDE=zink \
        __EGL_VENDOR_LIBRARY_FILENAMES=$XW_MESA/share/glvnd/egl_vendor.d/50_mesa.json GBM_BACKENDS_PATH=$XW_MESA/lib/gbm \
        VK_ICD_FILENAMES=$XW_MESA/share/vulkan/icd.d/virtio_icd.aarch64.json \
        "$XW" :$X ${XWAYLAND_GEOMETRY:--hidpi} -noreset > "/tmp/xwayland-$$.log" 2>&1 &
else
    LD_LIBRARY_PATH= LIBGL_DRIVERS_PATH=$XW_MESA/lib/dri MESA_LOADER_DRIVER_OVERRIDE= \
        "$XW" :$X -shm ${XWAYLAND_GEOMETRY:--hidpi} -noreset > "/tmp/xwayland-$$.log" 2>&1 &
fi
fi
# Full screen, Xwayland draws in the screen's pixels (a Retina screen's
# scale 2: without -hidpi it drew in points, at half the size), and the
# UI is scaled up to match: Chromium (Steam's web helper) and GTK take
# their scale from Xft.dpi.
export DISPLAY=:$X
# Until the server answers, not until its socket's file is there: a killed
# run leaves the file, and then the window manager and xrdb below found no
# server (no window manager: no keyboard focus for a game's window).
for _ in $(seq 300); do LD_LIBRARY_PATH= "$XRDB" -query > /dev/null 2>&1 && break; sleep 0.1; done
# Cursors at the UI's scale too: a theme, 24 points.
export XCURSOR_SIZE=$((24 * ${STEAM_SCALE:-1}))
if [ -n "${CURSORS:-}" ]; then
    export XCURSOR_PATH=$CURSORS XCURSOR_THEME=Vanilla-DMZ
fi
printf 'Xft.dpi: %s\nXcursor.size: %s\nXcursor.theme: Vanilla-DMZ\n' "$((96 * ${STEAM_SCALE:-1}))" "$XCURSOR_SIZE" | LD_LIBRARY_PATH= "$XRDB" -nocpp -merge
# A window manager: without one, nothing gives Steam's window (or its
# maximize button) the screen, and the rest of the display stays black.
# openbox (openbox.xml): a window fills the screen unless it's a dialog,
# a new one takes the focus, a game gets full screen when it asks, Alt-Tab
# goes between windows.
if [ -n "${WM:-}" ] && [ -z "${STEAM_NO_WM:-}" ] && [ -z "${X_RUNNING:-}" ]; then
    LD_LIBRARY_PATH= XDG_DATA_DIRS=$(dirname "$WM")/../share \
        "$WM" --config-file "$(dirname "$0")/openbox.xml" > "/tmp/wm-$$.log" 2>&1 &
fi

STEAMROOT=$HOME/.local/share/Steam
# GL: nixpkgs' Mesa, set up in the root by setup.sh (glvnd's vendor
# libraries in /usr/lib/aarch64-linux-gnu, their newer dependencies in
# /usr/lib/macwl-mesa), llvmpipe in each client. Steam's own libraries come
# before the runtime's, as its RUNPATH ($ORIGIN) made them when the
# runtime's ld.so.cache was in use (glibc 2.44 has none).
export LD_LIBRARY_PATH=/usr/lib/macwl-mesa:$STEAMROOT/steamrtarm64:/usr/lib/aarch64-linux-gnu:/usr/lib
# With STEAM_UI_GPU and the GPU on, Zink on Venus instead (macwl-run's
# MESA_LOADER_DRIVER_OVERRIDE): for the web helper's GPU process (ANGLE on
# GLX) and its own compositor (SDL on GLX; with Steam's
# LIBGL_KOPPER_DISABLE, Mesa's GLX on DRI3). With llvmpipe, scrolling the
# store took ~9 cores (docs/steam.md, "Steam's UI on the GPU").
if [ -z "${STEAM_UI_GPU:-}" ] || [ -z "${XW_GLAMOR:-}" ]; then
    unset MESA_LOADER_DRIVER_OVERRIDE
    export LIBGL_ALWAYS_SOFTWARE=1
fi

cd "$STEAMROOT" || exit 1
if [ -n "$GUEST_PS" ]; then
    while sleep 30; do
        { date; for d in /proc/[0-9]*; do
            printf '%s %s | %s\n' "${d#/proc/}" "$(tr '\0' ' ' < "$d/cmdline" 2>/dev/null | cut -c1-200)" "$(grep '^State' "$d/status" 2>/dev/null)"
        done; } >> "$GUEST_PS"
    done &
fi
if [ -n "$GUEST_COMMAND" ]; then
    exec "$GUEST_COMMAND" "$@"
fi
if [ -n "$STEAM_DIRECT" ]; then
    exec "$STEAMROOT/steamrtarm64/steam" -noverifyfiles "$@"
fi
exec "$STEAMROOT/steam.sh" -noverifyfiles "$@"
