#!/bin/bash
# Inside the guest (the Steam Runtime root, docs/steam.md): rootful Xwayland
# on display :5 as a window of the compositor, then Steam. Copied to
# $HOME/bin by scripts/steam/setup.sh; scripts/steam/run.sh starts it.
#
#   XW, XW_MESA          Xwayland and the Mesa it draws GLX with (nixpkgs')
#   XWAYLAND_GEOMETRY    "-geometry WxH" (default: full screen)
#   STEAM_DIRECT=1       run steamrtarm64/steam itself, not steam.sh
rm -f /tmp/.X5-lock
# Xwayland is a Nix program: its own libraries, not the runtime's. -shm: no
# glamor (its GBM buffers can't be shared yet, docs/steam.md); GLX then
# comes from Mesa's software driver, which needs LIBGL_DRIVERS_PATH.
LD_LIBRARY_PATH= LIBGL_DRIVERS_PATH=$XW_MESA/lib/dri MESA_LOADER_DRIVER_OVERRIDE= \
    "$XW" :5 -shm ${XWAYLAND_GEOMETRY:--fullscreen} -noreset > "/tmp/xwayland-$$.log" 2>&1 &
for _ in $(seq 300); do [ -e /tmp/.X11-unix/X5 ] && break; sleep 0.1; done
export DISPLAY=:5

STEAMROOT=$HOME/.local/share/Steam
# GL: nixpkgs' Mesa, set up in the root by setup.sh (glvnd's vendor
# libraries in /usr/lib/aarch64-linux-gnu, their newer dependencies in
# /usr/lib/macwl-mesa), llvmpipe in each client. Steam's own libraries come
# before the runtime's, as its RUNPATH ($ORIGIN) made them when the
# runtime's ld.so.cache was in use (glibc 2.44 has none).
export LD_LIBRARY_PATH=/usr/lib/macwl-mesa:$STEAMROOT/steamrtarm64:/usr/lib/aarch64-linux-gnu:/usr/lib
unset MESA_LOADER_DRIVER_OVERRIDE
export LIBGL_ALWAYS_SOFTWARE=1

cd "$STEAMROOT" || exit 1
if [ -n "$STEAM_DIRECT" ]; then
    exec "$STEAMROOT/steamrtarm64/steam" -noverifyfiles "$@"
fi
exec "$STEAMROOT/steam.sh" -noverifyfiles "$@"
