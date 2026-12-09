# KDE Plasma

KDE Plasma 6 (nixpkgs' aarch64-linux build) under `macwl-run`, in
macwl-shell. Status (2026-12-09): KWin runs nested in macwl's compositor,
compositing on the GPU, and Plasma's shell runs in it: the desktop and its
wallpaper, the panel (launcher, task manager, system tray, clock), the
launcher's menu, and apps started from it (Dolphin, Konsole) with
Breeze's decorations. Wayland and X11 programs both run
(KWin's own Xwayland). Full screen on a Retina display at its every pixel
(scale 2), with KWin's cursor as the Mac's; Konsole's bash runs Linux
programs first and the Mac's after them (`open`, `pbcopy`, `git`).

## Running it

```sh
scripts/kde/run.sh               # Plasma full screen in macwl-shell; Cmd+Q quits
scripts/kde/run.sh konsole       # other programs too: each argument one command line
scripts/kde/steam.sh             # Steam in the running session (or Steam in Plasma's launcher)
```

`KDE_HEADLESS=/tmp/mwkN KDE_SECONDS=40 scripts/kde/run.sh` runs it against
the headless compositor instead (frames in the directory; the last one, as
`frame-last.ppm`, three seconds before the end). Everything it keeps lives in
`$MACWL_KDE` (default `~/Documents/macwayland-kde`): `profile`, the programs
(`scripts/kde/profile.nix`, built once and kept as a Nix GC root; remove the
link for a newer nixpkgs), and `home`, the guest's `$HOME` (KDE's settings
and caches, apart from the Mac's own).

## How it fits together

```
 Plasma (plasmashell, kded6, kactivitymanagerd, apps; X11 apps via Xwayland)
   │  Wayland (wayland-kde), dma-bufs on the GPU
   ▼
 kwin_wayland --socket wayland-kde --scale 2 --xwayland  (Wayland backend)
   │  Wayland (wayland-mac): one window, its output's layers as subsurfaces
   ▼
 macwl-shell (or the headless macwl-compositor)
```

All of it is one host (`macwl-run --serve`, docs/processes.md), with the GPU
on (docs/gpu.md: Venus, Zink on it). `run.sh` starts, in order: the
compositor, the host, the session bus, then KWin, which starts `plasmashell`
once it's ready (and any programs given). The bus starts its services
(`kactivitymanagerd`, `kded6`, `ksplashqml`, ...) as Plasma asks for them,
from the profile's `share/dbus-1/services` (`XDG_DATA_DIRS`); they're
KWin's clients, so the bus has `WAYLAND_DISPLAY=wayland-kde` while KWin
itself has the Mac's display.

The profile is a NixOS-like system profile: aarch64-linux packages from
nixpkgs' cache, joined by the Mac's `buildEnv` (it only makes links, so
nothing is built for Linux), with `bin`, `lib/qt-6/plugins`, `lib/qt-6/qml`,
`share` and `etc/xdg`. The guests get the environment NixOS's Plasma session
would set (`PATH`, `XDG_DATA_DIRS`, `XDG_CONFIG_DIRS`, `QT_PLUGIN_PATH`,
`QML2_IMPORT_PATH`, `XDG_CURRENT_DESKTOP=KDE`, `KDE_FULL_SESSION`, ...),
through `MACWL_ENV_*`.

### KWin nested

KWin 6's Wayland backend composites with OpenGL only: its QPainter path is
gone, and it renders into GBM buffers it hands the host as dma-bufs
(`zwp_linux_dmabuf_v1`, whose main device must be a render node KWin opened).
So the GPU is a must here, where Steam and GTK apps can do without. KWin
finds render nodes through udev, which isn't here: `KWIN_RENDER_NODES=
/dev/dri/renderD128` names macwl-run's. The rest of its device lookup is
libdrm's (`drmGetDevices2`), which reads the node's `/sys` entries the
runtime already has.

Its output is one xdg_toplevel whose own buffer is a **single pixel**
(`wp_single_pixel_buffer_manager_v1`, black) stretched to the output by its
viewport, with what it draws in subsurfaces on that, one per output layer.
It paces its frames by **presentation feedback** (`wp_presentation`), and
won't start without either. The compositor has both now:

- a single-pixel buffer reaches the host as a 1x1 image (the viewport does
  the rest), so the window is mapped and its subsurfaces shown;
- what was committed by a refresh is reported presented at it, with the
  refresh period, timed on the guests' `CLOCK_MONOTONIC` (the clock id
  given is Linux's, 1), which is the host's `CLOCK_UPTIME_RAW`
  (`crates/runtime/src/vdso.rs`). A commit replaced before a refresh is
  reported discarded (Smithay's).

**Scale.** A nested KWin 6.8 takes its output's scale from the host's
**preferred fractional scale** (`wp_fractional_scale_v1`), 1 when there's
none: `--scale` is only what it starts with, gone at the first configure,
and its own output setting (System Settings' or `kscreen-doctor`'s "Scale",
saved in `kwinoutputconfig.json`) changes nothing (`applyChanges` leaves it
out). The compositor offers the screen's scale, 2 on a Retina display:
KWin draws 3600x2262 pixels for an 1800x1131-point screen and shows them at
its size through the viewport.

**Cursor.** KWin draws its cursor on the GPU too, a dma-buf the size of the
cursor in pixels with a viewport for its size in points; the compositor
reads it (the viewport gives its scale) and hands it to the Mac as an
image. Three things in the way:

- KWin flushes and commits with no fence (Linux's implicit sync would hold
  a reader back): the first cursor came before its drawing. A cursor with
  no fence told is read again at the next 12 refreshes.
- KWin commits its cursor only when the `wl_buffer` changes. Given back at
  once, the buffer shown was drawn again (the arrow after the busy cursor)
  and never committed; the compositor keeps it till the next replaces it,
  as a Linux compositor keeps the one it shows.
- macwl-shell made its `NSCursor`s from 32-bit little-endian BGRA
  (`AlphaFirst | ThirtyTwoBitLittleEndian`), which AppKit read as A, R, G,
  B: Breeze's black arrow came out clear, its white edge left. Now R, G, B,
  A, AppKit's own layout. (Only image cursors take that path: other
  clients name theirs, `wp_cursor_shape_v1`.)

What KWin lacks from the host and does without: `xdg_toplevel_icon_manager_v1`,
`zwp_keyboard_shortcuts_inhibit_manager_v1` (macwl-shell keeps Cmd+Q for
itself either way).

## Steam

Valve's arm64 Steam (`scripts/steam/setup.sh`, docs/steam.md) runs in the
session as one of its programs: `scripts/kde/steam.sh`, from a Mac
terminal, Konsole, or Plasma's launcher (`run.sh` adds Steam to it once
it's set up, as `~/.local/share/applications/macwl-steam.desktop` in the
guest's home; the entry runs the script, a Mac program).

Steam keeps its own root, the Steam Runtime's: its programs are built for
a Debian-like layout (`/lib/ld-linux-aarch64.so.1`, `/usr/lib/aarch64-linux-gnu`,
a Linux `/etc`), which the Mac's `/` isn't, where the Nix programs Plasma
is made of need none. The two meet through sockets: `--root` binds `/tmp`
(KWin's Wayland socket is in `/tmp/macwl-kde-$UID`, its Xwayland's in
`/tmp/.X11-unix`), `/nix`, the Mac user's home and `$XDG_RUNTIME_DIR`
through. The script joins the session's host with Steam's root (a client
sends its root and binds to the host, docs/processes.md), and runs
`scripts/steam/guest.sh` with `X_RUNNING=1`: Steam's windows go to KWin's
Xwayland (rootless, in the screen's pixels; `Xft.dpi` gives Steam the
screen's scale), KWin manages them (decorations, focus, Alt-Tab): no
Xwayland nor openbox of its own. Sound: PulseAudio on the Mac, as Steam's
own session has it, at `$XDG_RUNTIME_DIR/pulse/native`, started with
Steam (unless one's there) and stopped with it.

Steam's UI draws on the GPU (docs/steam.md, "Steam's UI on the GPU"): its
web helper's GPU process and its own compositor get Zink on Venus
(`webhelper_gpu.txt`: `ANGLE (Mesa, zink Vulkan 1.4(Virtio-GPU Venus
(Apple M5 Pro) ...)`), presenting through KWin's Xwayland's DRI3, which
draws with glamor. With llvmpipe (`STEAM_UI_SOFTWARE=1`) scrolling the
store took ~9 cores. Two things it took:

- **The GPU's environment in the client.** A client of a host builds its
  guest's environment from its own (docs/processes.md), Zink's
  `MESA_LOADER_DRIVER_OVERRIDE` among it, though the GPU is the host's:
  without `gpu/build.sh`'s variables, `steam.sh` gave Steam none, and Mesa
  fell back to llvmpipe without a word.
- **KWin's X display.** KWin takes the first X display without a live
  lock, and checks a lock's pid with `kill(pid, 0)`. The pid is a guest
  pid, KWin's own, the same in every session (100001), so a session that
  didn't end cleanly left `:0` "taken" for good and KWin moved to `:2`
  (it takes two). `run.sh` frees the displays no server answers on before
  KWin starts and writes the one KWin takes to `$XDG_RUNTIME_DIR/xdisplay`
  for `steam.sh` (`STEAM_XDISPLAY` overrides it).

Measured headless, 1920x1200, signed in, at rest: the web helper's
processes take ~0.7 cores, KWin and Xwayland ~0.4 (`macwl-run --ps`).
Steam stops with its own Exit; stopping `steam.sh` (the client) leaves
Steam's processes in the host, and the next start finds "Steam is already
running".

## What the runtime needed

- **`CLONE_PIDFD`**: KWin starts programs with QProcess, whose forkfd
  checks for pidfds with `waitid(P_PIDFD, INT_MAX)` (EBADF: they're there,
  as they are) and then clones with `CLONE_PIDFD | CLONE_VFORK | CLONE_VM`,
  which was refused (EINVAL), so nothing KWin started ever ran. The parent
  now gets a pidfd for the child where clone's `parent_tid` points, made
  once the child is in the process table; `CLONE_PARENT_SETTID` with it is
  EINVAL, as on Linux. Test: `one_vm_process_model` (`procs.c`, `model`).
- **`FIONREAD` on a pty master**: Linux counts what the slave wrote, there
  to read; Darwin always says 0. KPty (Konsole's) reads what `FIONREAD`
  says is there when its notifier fires, and takes 0 for the end: it
  stopped reading, and bash's prompt never showed nor did anything typed.
  A pty master's count is now the tty's output queue (`TIOCOUTQ`). Test:
  `fionread_on_a_pty_master_counts_the_slaves_output`.
- Qt logs to the journal when it finds one to log to; it doesn't, and the
  messages went nowhere: `QT_FORCE_STDERR_LOGGING=1`.
- With the Mac's `/` as the guests' root, libusbmuxd (Solid's iPhone
  backend, in plasmashell) found the Mac's own `/var/run/usbmuxd`, which
  hung up on its Linux requests, and reconnected in a tight loop (~100,000
  connects a second, a core). `USBMUXD_SOCKET_ADDRESS` names a socket that
  isn't there instead, which it waits for with inotify.
- Mac programs from the session, as `scripts/session.sh` has them
  (`MACWL_MAC_PROGRAMS=1` for the host): `PATH` is the profile's, then the
  Mac's. Bash reads the Mac's `/etc/bashrc`, which nix-darwin's puts the
  Mac's `PATH` first in again: `NOSYSBASHRC=1`.

The headless compositor writes a frame asked for (`frame-last.want`) within
a quarter of a second even when nothing is drawing (a host `tick` at each
refresh): an idle KWin commits nothing, so before, the ask waited for the
next commit.

## Not yet

- **The session around the shell.** `startplasma-wayland` isn't used:
  no ksmserver (logging out from Plasma doesn't work: "Could not load a
  session backend"; Cmd+Q ends the session), no autostart, no
  `plasma-setup-xwayland` (its NixOS path). Nested KWin under
  `startplasma-wayland` is how Plasma's own developers run a session inside
  another, and is the next step.
- **The screen locker can't check a password.** Linux PAM reads the Mac's
  `/etc/pam.d`, which has no `kde` service; its `other` is `pam_deny`, so
  every password fails. `run.sh` turns off locking by itself (`Autolock`,
  `LockOnResume`) and the password (`RequirePassword=false` in
  `kscreenlockerrc`), at each start: a lock (Meta+L) ends at any key or
  move. A PAM service of the session's own needs `/etc/pam.d` to be other
  than the Mac's (a bind, which only `--root` has).
- PipeWire (screen sharing, the media monitor), PulseAudio (sound; Steam's
  `pulseaudio-mac` would do), udisks2, NetworkManager, UPower, the XDG
  portal: none run, and Plasma says so in its log.
- Measured: nothing yet (latency through two compositors, frame pacing at
  120 Hz on the shell).
- macwl-shell leaves the notch's band at the top of the screen out, so the
  desktop is 1800x1131 points on a 1800x1169 one.
