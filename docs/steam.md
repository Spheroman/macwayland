# Steam

Valve's native arm64 Linux Steam client under `macwl-run`, in macwl-shell.
Status (2026-11-25): the client updates itself, starts its web UI
(steamwebhelper, CEF 126) and shows its **login window** in macwl-shell
(and in the headless compositor). Signing in works: the user signed in
in macwl-shell on 2026-11-25 (the client logged on to Steam's servers, and
its main window's popups came up). The library, the store and friends
show, and a game downloads and installs (Balatro, from Steam's content
servers). Games: Balatro runs through Steam's own launch (x86-64 Proton
under FEX), and Deadlock (arm64 Proton, FEX's ARM64EC for its x86 code)
gets to its main menu's first dialog, drawn by DXVK on lavapipe (see
"arm64 Proton: Deadlock").
Rendering is software by default (llvmpipe in each client, Xwayland
without glamor); with `STEAM_GPU=1` games get Venus and Xwayland draws
with glamor (see "On the GPU"), and with `STEAM_UI_GPU=1` as well, Steam's
own UI draws on the GPU too (see "Steam's UI on the GPU"). In the KDE
session (`scripts/kde/steam.sh`, docs/kde.md) Steam's UI is on the GPU by
default.

## Running it

```sh
scripts/steam/setup.sh     # once: download, unpack, build the guest root
scripts/steam/run.sh       # Steam full screen in macwl-shell; Cmd+Q quits
```

`STEAM_HEADLESS=/tmp/mwsN STEAM_SECONDS=240 scripts/steam/run.sh` runs it
against the headless compositor instead (frames in the directory, which
must be new, empty, or an earlier run's: run.sh empties only a directory it
made, and refuses any other). Run it under `caffeinate -d` when unattended. Everything lives in
`$MACWL_STEAM` (default `~/Documents/macwayland-steam`): `pkg/` the
client's packages, `home/` the guest's `$HOME` (Steam itself in
`home/.local/share/Steam`, its logs in `.../Steam/logs`), `root/` the
guest's `/`, `roots/` Nix GC roots.

### What setup.sh does

1. **Download** the arm64 client from Valve's CDN only: the manifest
   `client-update.steamstatic.com/steam_client_publicbeta_linuxarm64` (the
   arm64 client is in the public beta), then each package it lists (22,
   ~540 MB), each checked against the manifest's SHA-256. Steam's own
   updater later fetches its `.vz` packages from the same host.
2. **Unpack** them as the bootstrapper would: plain zips whose paths use
   backslashes (made into directories), the packages kept in `package/`,
   `package/beta` = `publicbeta`, `steamrt64` a link to `steamrtarm64`
   (steam.sh runs `steamrt64/steam`), `.steam-enable-steamrt64-client`.
   This follows the community installers (UbuntuAsahi/steam-arm64,
   chaitan3/steam_installer_linuxarm64), which run the same client under
   muvm on Asahi.
3. **Build the guest root** from the Steam Runtime Steam ships:
   `steamrtarm64/pv-runtime/steam-runtime-steamrt/steamrt3c_platform_*`
   (Debian 11 based, glibc 2.31). Its depot is deduplicated and has no
   symlinks; `usr-mtree.txt.gz` lists the real layout (1087 directories,
   6038 files, 1132 links), which `steamroot.py mtree` applies, as
   pressure-vessel would. `/etc` from the runtime's, plus `passwd`,
   `group`, `hosts`, `resolv.conf`, `localtime`.
4. **Graphics, as pressure-vessel imports the host's**: the runtime's Mesa
   (20.3) ships without drivers. nixpkgs' Mesa needs a newer glibc, so the
   root gets nixpkgs' glibc 2.44 over the runtime's 2.31 (the old one kept
   in `runtime-glibc-2.31/`; pressure-vessel does the same when the host's
   is newer), glvnd's Mesa vendor libraries (`libGLX_mesa`, `libEGL_mesa`)
   in place of the runtime's, and their dependencies, newer than the
   runtime's copies, in `/usr/lib/macwl-mesa`, first on `LD_LIBRARY_PATH`.
   nixpkgs' glibc has no `ld.so.cache`, so `LD_LIBRARY_PATH` also names
   the runtime's library directories, after Steam's own (`steamrtarm64`,
   which its `$ORIGIN` RUNPATH found first before).

### What run.sh does

`macwl-run --root $S/root` runs `home/bin/steam-guest.sh`
(`scripts/steam/guest.sh`): a **rootful Xwayland** (nixpkgs', a Nix program
inside the root, `/nix` being bound in) on `:5` as one window of the
compositor, then `steam.sh`. Steam's windows are X11 only: steamwebhelper
links libX11, and Wayland serves Steam only for display information. Rootful
Xwayland is an ordinary Wayland client, so the compositor needs nothing new.
An X window manager, **openbox** (`scripts/steam/openbox.xml`): normal
windows maximized without a frame (Steam's CEF windows draw their own),
dialogs as dialogs, a new window focused (a game started from Steam gets
the keyboard), full screen when a window asks, Alt-Tab between them.
(matchbox before it showed one window at a time, Steam's over the game;
none at all left a game without keyboard focus, so a Source 2 game, which
idles unfocused, stayed black.) guest.sh waits for Xwayland to answer
before starting it: a killed run's socket file is no sign of a server.
In macwl-shell Xwayland runs `-hidpi`: it draws in the screen's pixels
(3600x2262 below the notch on the M5 Pro's display, scale 2), which it
can tell since the compositor puts every window on its output
(`wl_surface.enter`); before, it drew in points, at half the size. Not
`-fullscreen`: with `wp_viewporter`, which the compositor has now, that
keeps the X screen at its `-geometry` (640x480 without one) and scales it
to the output. Rootful Xwayland's RandR modes say 60 Hz whatever the
output's refresh (and games cap their frame rate there): run.sh runs a
copy patched to the screen's refresh (`xwayland-hz.py`), 119.98 Hz here.
A game's mouse-look: the compositor has `zwp_relative_pointer_v1` and
`zwp_pointer_constraints_v1`, and the shell holds the Mac's cursor still
while a client has the pointer locked, and also while a client's cursor is
hidden: rootful Xwayland never locks the pointer, so a game's mouse-look
hides the cursor and turns by raw motion. The cost is that an X client that
hides the cursor and draws its own from ordinary motion sees it stuck
until the cursor shows again. A lock ends when its surface unmaps or loses
focus, and a confinement keeps the pointer inside the surface's input
region (and the constraint's region). A game's exclusive full screen
(a mode switch through Wine's XRandR) still hangs it: borderless only.
For games, `STEAM_SCREEN=1920x1200` makes the X screen that size,
stretched over the display (`-fullscreen -geometry`, through the
compositor's viewport): a borderless game at that size fills the display
and reaches it without a copy into a bigger X screen (Deadlock's menu,
headless at 3600x2262: p99 23 -> 16.5 ms, 1% low 42 -> 55 fps, 624 -> 38
frames a minute over 16.7 ms). Steam's UI is drawn at that size then,
and looks softer. Steam's UI is scaled to match
by `Xft.dpi` (192: Chromium and GTK read it; Steam's own
`STEAM_FORCE_DESKTOPUI_SCALING` isn't in this build), and the output says a
physical size of 96 dpi per point for X clients that scale by RandR. GLX: the
client renders with llvmpipe (`LIBGL_ALWAYS_SOFTWARE=1`) and presents with
XPutImage/MIT-SHM; Xwayland itself runs with `-shm` and Mesa's software GLX
provider.

**No container.** steam.sh runs the arm64 client itself, not in
pressure-vessel; steamwebhelper is started from it directly too. The client
restarts the web helper without its sandbox after the first failure
("Disabling sandbox due to a previous crash"), so neither namespaces nor
setuid are needed. `steam-runtime-launcher-service` (the container's
launch service) crashes on startup and is disabled by the client; nothing
needed it so far. Games will run in the Steam Linux Runtime container;
see "What's left".

## What the runtime needed

Found one after the other, with `MACWL_STRACE`, `MACWL_FAULTS` and Steam's
own logs (`Steam/logs`: `console_log`, `cef_log`, `webhelper*`,
`steamui_html`, `transport_*`):

- **System V semaphores** (`semget`, `semctl`, `semop`, `semtimedop`): the
  client's thread library (tier0) makes its named mutexes and events of
  them. Sets are the host's; a blocked `semop` waits on its thread's waker
  and parks like other waits; `SEM_UNDO` is applied at exit.
- **System V shared memory** (`shmget`, `shmat`, `shmdt`, `shmctl`): X11's
  MIT-SHM. Each segment is a shared memory object mapped shared.
- **`mknodat`** for FIFOs (the client's single-instance pipe).
- **`flock`** on a file the host can't lock (`/proc/self/cmdline`).
- **Abstract socket names** were files that stayed after their socket
  closed, so a second Xwayland start got EADDRINUSE: now a name whose
  owner's lock (held for the socket's life) is free is free.
- **epoll lost edges**: registering a filter passed kevent an output slot
  for errors, which it filled with a pending event instead, consumed for
  good with `EV_CLEAR`. Xwayland adds then modifies each new client's
  socket; what the client sent in between was never reported and both
  waited for ever. Changes now ask for receipts (`EV_RECEIPT`).
- **epoll and closed files**: an entry stayed under its fd number after the
  file closed (Linux drops it), so the client's EPOLL_CTL_ADD of a new
  socket with the same number got EEXIST. Entries remember their open file
  by a serial number.
- **`F_SETFL` on a kqueue-backed fd** (inotify, eventfd, timerfd, signalfd,
  epoll): macOS sets the flags, then answers ENOTTY for the FIONBIO ioctl it
  makes after. glib aborts when its inotify fd can't be made nonblocking,
  which killed every web UI renderer.
- **`SO_PASSCRED` / `SCM_CREDENTIALS`**: Chromium's zygote learns each
  child's pid from the browser, which reads it from the credentials of the
  child's ping over a socket pair. Every process of a host is one Mac
  process, so the sender queues its credentials for its peer as it sends.
  Without them every zygote fork was killed ("Zygote could not fork ...
  child_pid -1"), so the GPU process never started.
- **Read-only `/dev/shm` objects**: Chromium hands its children read-only
  fds of shared memory. Hypervisor.framework won't map memory the host can
  never write, and a POSIX shm object can't be mapped private as a file is,
  so the open also keeps the object open read-write (a "writable twin"),
  which is what gets mapped; the guest's mapping stays read-only. A
  read-only fd passed from another process has no twin (Chromium's GPU
  process gets its shared memory so); its mapping shares the writable
  window of the object that the sender has.
- **`/proc/<pid>/task` link count** (2 + threads): Chromium checks for 3
  before a zygote forks.
- **`F_GETFL` on generated `/proc` files** says O_RDONLY (their host fd is a
  writable shared memory object); Chromium CHECKs it.
- **`/proc/net/tcp` and `tcp6`, and socket identities**: the client asks
  lsof (`lsof -F upnR -i TCP@127.0.0.1:PORT`) which process opened each web
  UI connection, and rejects those it can't place (Steam says "lsof is
  required"). macOS gives sockets no inode (`st_ino` 0), so a socket's
  identity is the kernel's handle for it (`proc_pidfdinfo`), which also
  names a Unix socket's peer; `/proc/<pid>/fd` links, `stat` and the TCP
  tables use it. (It also fixed the SOCK_SEQPACKET bookkeeping, which keyed
  sockets by `st_ino` and so took every socket for one after the first.)

Tests: in `linux-abi`, `passcred_gives_the_senders_pid`,
`proc_net_tcp_lists_sockets`, and additions to `abstract_sockets`,
`epoll_on_pipes`, `eventfd_and_timerfd` and the `/proc` stat test;
`guest/shm.c` for read-only shared memory. System V semaphores and shared
memory have no test of their own yet (Steam is the only one so far).

## What's left

- **Some glyphs show as boxes** (in the friends list): fonts the root
  lacks (emoji, likely).
- **What Steam installs for a Windows game on arm64**: installing Balatro
  also brought **Proton Experimental** (its x86-64 build: `wine` is an
  x86-64 ELF), **FEX** (Valve's packaging, app 3127680, a compatibility
  layer: `fex-compat-tool`, with a `TSOEnabled` setting) and **Steam Linux
  Runtime 4.0** (its arm64 pressure-vessel, a platform with arm64, x86-64
  and i386 libraries). So FEX comes from Valve through Steam. Valve's FEX
  layer itself calls `unshare(CLONE_NEWUSER | CLONE_NEWNS)` and writes
  `/proc/self/uid_map`, as pressure-vessel does: games need the namespaces
  below either way.
- **The GPU**: `STEAM_GPU=1` (Venus; Xwayland with glamor, so DRI3 for
  Vulkan clients: docs/gpu.md "DRM format modifiers"). Steam's own GL
  clients draw with llvmpipe unless `STEAM_UI_GPU=1` (`run.sh` leaves it
  off; the KDE session turns it on: "Steam's UI on the GPU").
- **libnm crash**: the first web helper of some starts dies in libnm's
  initialization: `g_quark_from_static_string` compares against a quark
  string at an address in `steamclient.so`'s range of the web helper, then
  unmapped. It's timing-dependent (it doesn't happen under `MACWL_STRACE`)
  and the client restarts the helper, which then works: a race between
  threads loading and unloading libraries in the guest, which our timing
  shows. Not chased further.
- **Sharpness**: the frame reaches the screen 1:1 (3600x2338 at scale 2,
  checked from a screen capture). Text is drawn by Skia/FreeType, thinner
  and lighter than Core Text, which can read as softer; Mac-like font
  settings (no hinting, grayscale) changed no pixel of Steam's text.
- Smaller gaps seen in the logs: `msync`, `sched_setscheduler`,
  `sched_getattr`, `name_to_handle_at`, `landlock_create_ruleset`, udev
  (Steam polls for USB devices every 3 s), `/proc/<pid>/oom_score_adj`,
  `/proc/bus/pci`, a D-Bus session and system bus. (Netlink sockets are
  there now for listing the network, see "arm64 Proton: Deadlock".)
- **Games and the container**: Steam runs native Linux games, and Proton,
  inside the Steam Linux Runtime container (pressure-vessel on
  bubblewrap), which needs user and mount namespaces. Both are there:
  `unshare`/`clone` with `CLONE_NEWUSER` (uid/gid maps, capabilities in
  the namespace), and a mount table per process (`crates/linux-abi/src/mount.rs`):
  `mount` (binds, `MS_REC`, read-only remounts, tmpfs, proc, devpts),
  `mount_setattr`, `umount2`, `pivot_root` and `chroot`, with
  `/proc/self/mountinfo` listing it. nixpkgs' bubblewrap 0.13 builds a
  container in a guest root (`bubblewrap_builds_a_container`), and so does
  pressure-vessel: see "Starting a Windows game" below.

## Starting a Windows game

What Steam runs to start Balatro (a Windows game; Steam picks Proton
Experimental for it, and on arm64 puts FEX in front):

```
steam-launch-wrapper -- reaper SteamLaunch AppId=2379780 --
  FEX-Emu/fex-compat-tool waitforexitandrun --
  SteamLinuxRuntime_4/_v2-entry-point --verb=waitforexitandrun --
  "Proton - Experimental"/proton waitforexitandrun Balatro.exe
```

`fex-compat-tool` (Python, arm64) runs the rest under FEX: the entry point
is an x86 shell script, pressure-vessel (`pressure-vessel-arm64`) builds the
container with the x86 graphics provider, FEX starts its FEXServer, and
Proton (x86-64 Python and Wine) runs inside. The first launch of a game
runs Steam's install-script evaluator the same way
(`proton run legacycompat/iscriptevaluator.exe`), which makes the Wine
prefix: about 80 s under FEX with a debug macwl-run.

Through all of that, on 2026-11-25: Wine starts in the container
(`wineboot`, `services.exe`, the prefix made), and the
evaluator finishes. What it took:

- **The x86 root** (setup.sh, `/usr/share/guestos/fex-mesa`): the x86
  loader patched to read `/etc/ld.so.cache` *after* the copies that could
  replace it; i386 listed in its `graphics_provider.json` (pressure-vessel
  looks for the provider's `ld-linux.so.2` too); `/etc/machine-id` in the
  arm64 root (bwrap binds it).
- **Paths**: `/proc/self/fd/N/…`, `/proc/self/cwd/…`, `/proc/self/root/…`
  continue from the directory the link names (libcapsule writes into the
  container through a directory fd so).
- **O_PATH** as Linux has it: the access mode and other flags ignored
  (libcapsule asks `O_RDWR | O_PATH` of directories); with `O_NOFOLLOW`, a
  symlink is opened itself (Darwin's `O_SYMLINK`) and `readlinkat(fd, "")`
  reads it (pressure-vessel resolves paths in a sysroot one component at
  a time so); a socket gives a stand-in fd under its name, as devices do
  (bwrap binds the Wayland and X sockets by fd).
- `O_CREAT | O_EXCL` of an existing file in a read-only mount is EEXIST,
  not EROFS (bwrap makes each bind target so, inside binds already
  read-only).
- **`dirfd` is an `int`**: FEX passes `AT_FDCWD` zero-extended
  (`0xffffff9c`); wineserver's `open(".")` failed with EBADF.
- **WFE/WFI don't trap** (`SCTLR_EL1.nTWE/nTWI`, as Linux sets them): FEX's
  threads wait with `WFE` in spin loops, and the trap became SIGILL, then
  nested faults in Wine's signal handling.
- **`mremap`** (shrink, grow in place, move; shared mappings stay shared),
  and **private views of a memfd that stay live**: wineserver keeps its
  session object (window classes, desktops) in a memfd its clients map
  `MAP_PRIVATE` read-only, and a copy at `mmap` time never saw new
  objects ("Failed to get shared session object for window class").
- **POLLHUP whatever was asked**: FEXServer waits for its watch pipe to
  close with `POLLPRI | POLLRDHUP` alone, and Darwin reports a hang-up only
  to a read; it outlived the game and Steam's reaper waited on it.
- **`madvise(DONTNEED)` keeps a loaded program's pages** (the segments
  macwl's loader copies in from the program and dynamic linker files): on
  Linux they're the file's, and dropping them reads the file again; here
  they read as zeros. FEX 2612 (Steam's update of 2026-12-07) drops the
  page after a reservation that ends where its program begins, and lost
  its ELF header and the start of its symbol table: the next lazily bound
  function was "undefined symbol: , version GLIBCXX_3.4.11" and every game
  under FEX ended at once. Pages a program wrote keep what it wrote (Linux
  would read the file again).
- **Reads and writes of regular files are whole**, however long: Wine
  loads a DLL whose sections aren't page-aligned in the file with one
  `pread` per section and doesn't check the count. Cut at 16 MiB, Blue
  Prince's `UnityPlayer.dll` (a 27 MB `.text`) ran zeros, which FEX ran as
  `add [rax], al`: an access violation in its TLS callback.

To debug a launch outside Steam, the environment `fex-compat-tool` logs
(`/tmp/fex-compat-tool-PID.log`) and the command line from
`logs/console_log.txt` make a script to run with `macwl-run --root`;
`PROTON_LOG=1` (`$HOME/steam-APPID.log`) and `STEAM_LINUX_RUNTIME_LOG=1`
(`SteamLinuxRuntime_4/var/slr-*.log`, the last one kept per game) say
what happened inside. `MACWL_FAULTS=1` shows faults that became signals.
`MACWL_SAMPLE=1` (host environment) samples where each running guest
thread is, about once a second, on stderr (pc and lr, with the file mapped
there), and every ten seconds lists the calls blocked for longer (a
`ppoll`'s files, a futex word's place and whether it has changed since
the wait began, whether a blocked read has bytes waiting): for a program
that spins or seems stuck.
`STEAM_SECONDS` and a release `macwl-run` (`cargo build --release -p
macwl-runtime`, signed the same way) make long runs bearable: a debug one
is several times slower in system-call-heavy code.

### Videos

A Windows game's videos go through Media Foundation, which Proton
decodes with GStreamer; PUKEY GODDESS SHOT TRICK (Unreal, D3D12) draws
its characters as H.264 videos, and they stayed empty. Two things:

- **FFmpeg 4**: Proton's only H.264 decoder is GStreamer's libav
  plugin, which needs FFmpeg 4 (`libavcodec.so.58` ...); Valve builds it
  only to compile the plugin and doesn't ship it, so the plugin failed
  to load (`libavfilter.so.7: cannot open shared object file`).
  `scripts/steam/proton-ffmpeg.sh` (from setup.sh, and from run.sh at
  each start, for a Proton installed or updated since) copies nixpkgs'
  x86-64 FFmpeg 4 and what it needs into each Proton's
  `files/lib/x86_64-linux-gnu/macwl-ffmpeg/`, their RUNPATHs made
  `$ORIGIN` and all but the four libraries the plugin needs renamed
  `mwl...` (`steamroot.py private`): Wine holds an older fontconfig, and
  libass took it for its own (`undefined symbol:
  FcConfigSetDefaultSubstitute`). The four are linked next to the
  plugin's directory, first on Proton's `LD_LIBRARY_PATH`; the
  libraries' glibc is the x86 root's, the same 2.44. Each game's
  GStreamer registry (`compatdata/APPID/gstreamer-1.0/`) remembers a
  plugin failed, so it is cleared. Then the videos decoded, but showed
  green: an empty NV12 frame.
- **Shared textures**: Unreal decodes on a D3D11 device of its own and
  shares each frame's texture, with a keyed mutex, with the device it
  draws with (DXVK's or vkd3d-proton's). Venus shares neither an optimal
  image nor a timeline semaphore (DXVK: `Failed to write shared resource
  info for a texture`, then, given the texture, `DxvkKeyedMutex: No fence
  provided` and a crash). The shared-images layer (docs/gpu.md, "Shared
  images") does both; setup.sh builds it for x86-64 into the x86 root,
  whose implicit layers pressure-vessel takes into a game's container.

### arm64 Proton: Deadlock

For Deadlock (app 1422450) Steam picks **Proton Experimental (ARM64)**
with **Steam Linux Runtime 4.0 (arm64)**: arm64 Wine, which runs the
game's x86-64 code with FEX's ARM64EC layer (`libarm64ecfex.dll`), DXVK
and VKD3D-Proton built for arm64. No FEX in front: the container,
pressure-vessel and Wine are arm64, and pressure-vessel takes its graphics
stack from the provider `/`, our root. Steam's command line:

```
steam-launch-wrapper -- reaper SteamLaunch AppId=1422450 --
  SteamLinuxRuntime_4-arm64/_v2-entry-point --verb=waitforexitandrun --
  "Proton Experimental (ARM64)"/proton waitforexitandrun
  Deadlock/game/bin/win64/deadlock.exe -steam -console
```

What it took, one stop after the other (2026-11-25):

- **CPU topology in sysfs** (setup.sh): arm64 Wine builds the registry's
  `CentralProcessor` keys, where FEX's ARM64EC layer reads the CPU's ID
  registers, from `/sys/devices/system/cpu`; without, FEX stopped with
  "Couldn't detect CPU features".
- **A Vulkan driver for arm64** (setup.sh): Mesa's lavapipe, its ICD in
  the root's `/usr/share/vulkan/icd.d`. pressure-vessel finds it in the
  provider and brings it, and its libraries, into the container. Before,
  DXVK found no driver ("Failed to create Vulkan instance") and the game
  took an access violation after. lavapipe is slow, but DXVK's D3D11
  device and swapchain come up on it.
- **AFP in `ID_AA64MMFR1_EL1`**, as Linux shows it. FEX takes ISAR2's
  RPRES to mean FRECPE and FRSQRTE are as precise as x86's RCPPS and
  RSQRTPS (12 bits), which they are only with `FPCR.AH`, and it sets AH
  only when MMFR1 shows AFP. With MMFR1 hidden whole, x86 code got 8-bit
  estimates: Steam Audio's Embree (`phonon.dll`) checks its ray-cylinder
  test at startup (`isa::Cylinder::verify()`), and an assertion dialog
  stopped the game there.
- **Netlink** (`NETLINK_ROUTE` link and address dumps) and the `SIOCGIF*`
  ioctls, from the host's interfaces. Wine's `nsiproxy.sys` (in a
  `winedevice.exe`) lists interfaces with `if_nameindex`, which glibc
  makes of a netlink dump; with no netlink it got NULL, dereferenced it
  with its interface list lock held (an access violation in
  `winedevice.exe` at startup, `handle_syscall_fault` in the log), and
  every later interface query waited on that lock for ever. The game made
  one (an IOCTL to `\\.\Nsi`) as it began loading its first map
  (`dl_hideout`), and its main thread never came back. `MACWL_SAMPLE`
  found it: the game's main thread blocked in a server wait, a thread of
  `winedevice.exe` in a futex wait with the lock's value (2).
- **Cache maintenance faults aren't writes.** `IC IVAU`/`DC CVAU` on a
  page with no entry yet fault with WnR set and CM set; taken for a write
  to LLVM's read-execute JIT code, it killed lavapipe's shader compiler
  thread (in `__aarch64_sync_cache_range`), and the game with it.

**Where it stops now.** About 40 s after Steam starts it (with a release
`macwl-run`), Deadlock loads its first map (`dl_hideout`), builds its
navigation, and draws its main menu's first dialog ("Early Development
Build", Panorama UI through DXVK on lavapipe) at about 3 frames a second;
the 3D scene behind it stays black, and a headless run has no input to
press OK. It goes on drawing that (15 minutes, 2026-11-25).

**On the GPU** (`STEAM_GPU=1`, 2026-11-25): DXVK makes its D3D11 device on
Venus ("Virtio-GPU Venus (Apple M5 Pro)", feature level 11_1) and Deadlock
draws its title screen there, full screen. It took:

- the GPU's sysfs leaving the rest of the root's `/sys` alone (with the
  GPU on, `/sys` had been the render node's tree only: the CPU topology
  went, and with it FEX's CPU features, "Couldn't detect CPU features" in
  every Wine process; test `the_gpus_sysfs_leaves_the_roots_own`);
- Venus's ICD in the root (`setup.sh`);
- `fillModeNonSolid` in KosmicKrisp (`gpu/kosmickrisp-macwl/0003`): DXVK
  skips a device without it;
- Xwayland with glamor (`XW_GLAMOR`, which `STEAM_GPU=1` sets) and DRM
  format modifiers in virglrenderer (docs/gpu.md), for DRI3: without
  DRI3, Mesa's X11 WSI has no GPU present path (the game's X connection
  broke at its first present; `MESA_VK_WSI_DEBUG=sw`, Mesa's software
  path, copies each frame through the X socket instead);
- for now, DXVK's submission timeout off
  (`MACWL_ENV_DXVK_CONFIG="d3d11.reproducibleCommandStream = True"`): while
  DXVK compiles its 4,864 cached pipelines at start, a fence took longer
  than its 5 s and it gave up the device ("GPU likely hung"). The GPU
  worker is one thread busy for those seconds, then idle.

It ran at about 3 frames a second there too (on lavapipe as well), and
neither the GPU (5% busy, DXVK's HUD) nor the game was why:

- **The X11 present path.** With Mesa's software present path, each frame
  goes to Xwayland as a `PutImage` over the X socket (Mesa uses MIT-SHM
  only with `VK_EXT_external_memory_host`, which Venus lacks, and DRI3);
  macOS gave Unix stream sockets 8 KiB of buffer, so a 9 MB frame took
  ~3,900 rounds of the client filling the socket and Xwayland reading it,
  each a wake on both sides. Linux's buffer sizes now (vkcube over X11:
  5 -> 67 fps; test `unix_stream_sockets_have_linuxs_buffers`).
- **The run queue**, under many threads that wake each other: a futex
  wake queued the woken task under the queue's lock, which sent signals
  to take CPUs back (its own CPU too) and woke every idle CPU. Now
  signals go after the lock, only CPUs whose tasks sleep are taken back,
  and one idle CPU is woken (guest/jobbench.c, 32 pairs of threads: 2,200
  -> 68,000 round trips a second; test `more_threads_than_cpus_keep_up`).

Its title screen drew at about 37 frames a second then through the
software path, and draws at 53 through DRI3, the GPU half busy (DXVK's
HUD: `MACWL_ENV_DXVK_HUD=fps,gpuload`). Still to do: DXVK's timeout while
it compiles at start, input in headless runs.

Then at about 93 (2026-11-27, title screen, headless, two runs each with
`MACWL_FRAME_INTERVAL_US=2000` so the compositor's 8 ms pacing doesn't
cap it: 47.5 and 58.1 before, 98.2 and 88.0 after; `STEAM_BIN` runs a
copy set aside). The GPU is 45-75% busy; the CPU side is what's slow,
found with `MACWL_SYSCALL_STATS=1`:

- the headless compositor wrote a 7 MB frame dump at every commit (now
  twice a second);
- `clock_gettime`, ~90,000 a second from the main thread, was a system
  call (~1 µs); a vDSO answers in the guest (~70 ns);
- a blocking read's first look was `poll` with no timeout, 5.6 µs on an
  empty macOS pipe, at each of wineserver's ~7,600 round trips a second;
  FIONREAD, 0.1 µs;
- a woken thread waited behind every busy thread's 10 ms slice; it goes
  first now;
- futex waits spin 50 µs before sleeping, and CPUs run at
  user-interactive QoS.

Frames vary: the fastest take 6.5 ms (~150 a second), the slowest 35 ms.
Then at about 127 (13 runs at 113-137): woken tasks no longer starve
the rest of the run queue (a thread preempted behind job threads that
wake each other could wait without end), and the run queue's lock spins
before it sleeps. The HUD reads up to 135 with DXVK's GPU load at 96%,
but the GPU itself is ~75% busy (`ioreg`'s Device Utilization): DXVK
counts the time a submission is in flight, Venus's round trips
included. About one run in seven is still slow (85-112, the GPU idle
more); what differs in those is still open.

The main thread is ~77% busy (`MACWL_SYSCALL_STATS=1`): 40% in the game,
13% in futex waits (on its job threads), 12% waking them (~22,000 wakes a
second; a wake costs 0.8 µs if the woken thread still spins, ~5 µs if it
sleeps, ~8 µs if it parked), 6% reading wineserver's replies. A system
call's trip out of the VM and back is ~0.94 µs. No single stall of the
main thread lasts 12 ms or more once the title screen is up
(`MACWL_SLOW_MS=12`). Other games: Blue Prince's title on DXVK, 339-378
-> 391-400 frames a second (uncapped); Balatro holds 82 either way (its
own cap).

Past the title (a click and Space through the compositor's `MACWL_TYPE`;
nothing in the menu is touched), the main menu is a 3D scene, 522 draws
and 85 render passes a frame: ~97 frames a second (three runs each,
86-113). It's the GPU path: the GPU itself is ~78% busy, Metal's
submission queue waits in the kernel ~70% of the time, and the render
server's ring thread, the one decoding the game's commands, works ~25%
of it, a third of that opening Metal render encoders (one a render
pass; each pass on Apple's tile GPU stores its tiles to memory). Fewer
or lighter passes (DXVK, KosmicKrisp) is what's left there. They turned
out not to be (docs/gpu.md, "Deadlock's main menu on the GPU"): Apple's
GPU loads and stores only the tiles a draw touches, and the time is in
the game's shaders, which KosmicKrisp translated with the precise float
math DXVK's float controls ask for; with D3D's rules
(`MESA_KK_D3D_FLOAT`, which `scripts/steam/run.sh` sets) the menu takes ~17% less GPU time a frame. On the way,
Wine's request/reply round trips got cheaper: blocking pipe and socket
reads and epoll waits look for up to 20 µs before they sleep
(`MACWL_FD_SPIN_US`), as one of the game's threads makes ~15,600
wineserver round trips a second (pipe round trip 11.4 -> 7.4 µs, with
wineserver's epoll on one side 12.8 -> 9.7).

It used to stop one to four minutes in: the game's main thread and four
others waited in `read` on their wineserver reply pipes for replies that
never came, and DXVK's submission waits timed out ("GPU likely hung", then
`VK_ERROR_DEVICE_LOST`). Every `epoll_wait` of wineserver's was failing
with EBADF: its epoll set's kqueue refused `kevent`, after a parked wait's
dup of it had been closed while a waiter thread of the host took its
event. Dups are closed only while no waiter takes events now (test
`epoll_waits_that_park_keep_their_set`). Blue Prince, drawing 200-odd
frames a second through the D3DMetal proxy, stopped the same way.

Also seen, twice in about fifteen launches: pressure-vessel-wrap (the
container's setup, for the game or the install script evaluator) hangs
in a `ppoll` on one fd with no timeout, right after it has copied the
runtime (`var/tmp-*`), before it locks the copy. Not found yet; a
relaunch gets past it. Looking for it turned up a `poll` on a regular file
at its end that never returned when the wait parked (fixed, test
`poll_on_a_regular_file_at_its_end`), not shown to be the same.

Not a problem, though the log looks like one: right after `tier0.dll`
loads, Wine says "out of memory for allocation" for sizes from 2 GiB down
to 1 MiB. That is tier0's allocator reserving address space below 2 GiB
(`zero_bits`, `NtAllocateVirtualMemory` with a 0x7fffffff limit), halving
on failure; the low 2 GiB can't hold it, as on Windows, and it falls back
to an allocation anywhere, which succeeds.

Disk writes at each launch (the SSD's wear): once the headless
compositor's frame dumps were gone, a launch wrote ~0.28 GB, about half
of it Proton copying DLLs into the prefix: DXVK's and vkd3d's (`d3d11`,
`dxgi`, `d3d9`, `d3d12core`... in `system32` and `syswow64`, ~63 MB) and
`steamclient.dll`/`steamclient64.dll` (~49 MB), every launch.
Proton's `copyfile_reflink` opens the destination with O_TRUNC and calls
`copy_file_range` for the source's size, which on btrfs is a reflink that
writes nothing; macwl answered EXDEV, so it fell back to
`shutil.copyfile` and wrote every byte. `copy_file_range` is a real copy
now (`crates/linux-abi/src/syscall/copy.rs`: Linux's checks and errors,
offsets or file positions), and a whole regular file copied into an empty
one is an APFS clone: `fclonefileat` of the source next to the
destination, `renamex_np(RENAME_SWAP)` into its name, and the guest fd's
host fd moved onto the clone with `dup2`; the destination keeps its mode,
flags and access time. Only when nothing else has that open file (a dup,
a fork's child, another thread in a call) and the file has one link;
otherwise, or off APFS, it copies. Open file descriptions of the
destination outside the process (an fd passed over a socket, another
`open` of the path) would keep the old empty file, as would POSIX locks
on it: a reflink keeps the inode, a swap can't. Tests
`copy_file_range_copies_and_clones` (linux-abi) and
`whole_file_copy_is_a_clone` (guest/copyrange.c, Proton's loop and an
fsync): 8 MiB copied for 4 KiB of the process's disk writes
(`proc_pid_rusage`), where writing the source took 8 MiB.

#### Startup time

From `run.sh` to Deadlock's title screen (2026-11-28, headless, Steam's
`logs/console_log.txt` and `shader_log.txt`, the Proton log, and the
compositor's commits), warm and with Steam's shader cache invalidated:

| | warm | cache invalidated |
|---|---|---|
| Steam up, `LaunchApp` | 6 s | 5 s |
| `CheckShaderDepotManifest` (network) | 10 s | 0 s |
| `ProcessingInstallScript`: a whole Proton container for `iscriptevaluator.exe` | 9 s | 10 s |
| `ProcessingShaderCache`: `fossilize_replay` of the 1.8 GB `.foz` | 0 | 35 s |
| game process to DXVK's swapchain | 14 s | 22 s |
| swapchain to title (the game loading; few frames) | ~35 s | ~45 s |
| title | ~80 s | ~120 s |

- Steam invalidates the cache ("Current buckets changed! Pruning old
  entries", then a replay for every installed game at the next launch)
  when the set of local driver buckets changes: a new Mesa build (the
  `venus / L7:` hash), or the GL bucket, `llvmpipe / L7:`, appearing or
  not. With the web helper on llvmpipe it's there; with `STEAM_UI_GPU=1`
  it isn't, so switching between the two costs a replay each time.
- pressure-vessel copies the runtime for each container (two a launch:
  the install script's and the game's) by applying `usr-mtree.txt.gz`,
  7,800 entries: ~4 s, most of it APFS itself. A `linkat` is ~200 µs
  natively too (a C loop on the same volume), and an
  open/`fchmod`/`futimens`/close ~105 µs; it writes no data (hard links).
- While the game loads, the guest is mostly idle (all threads' guest time
  under 20% of a CPU, `MACWL_SYSCALL_STATS=1`), and the host's vCPU threads
  run the guest ~0.8 cores' worth (`sample`), with some contention on
  one futex bucket's lock (~0.2 cores waiting) from the game's job threads.

#### New effects: pipeline libraries

The game's big stutters in play were pipelines it hadn't drawn before
(an ability's first use): DXVK, without graphics pipeline libraries,
compiles a whole pipeline at its first draw, and the draw waits. A cold
one took ~400 ms on average (83% of it Metal's frontend, MSL to AIR), a
warm one ~8 ms. And the draw-time compiles all went through Venus's
primary ring, one at a time: the game's 266 cached pipelines took 83-97
s on it, 16-19 s spread over 8 threads with their own rings.

KosmicKrisp has `VK_EXT_graphics_pipeline_library` now
(`gpu/kosmickrisp-gpl/`, work in progress, `MESA_KK_GPL=1`, which
`scripts/steam/run.sh` sets): DXVK compiles each shader as a library on
its worker threads, each on its own ring, ahead of the draw, and only
links at the draw (30-60 ms now, most of it Metal's backend; compiling
that at library time too is next). Deadlock plays with it at the same
frame rate. Linked pipelines don't do logic ops or emulated formats yet
(drawn without them, with a warning).

Metal caches its frontend's output by the compiling program's path: a
render server built in another place (another worktree) compiles
everything once, cold. And a new KosmicKrisp build changes the pipeline
cache's UUID: Steam replays its shader cache, and the game's first
launch compiles every pipeline it had (minutes, Metal's compiler on all
cores). Twice, right after such a compile (with and without pipeline
libraries), the game sat on a black screen with its GPU worker idle,
waiting on something not found yet; the next launch, warm, played.

## Steam's UI on the GPU

```sh
STEAM_GPU=1 STEAM_UI_GPU=1 STEAM_RELEASE=1 scripts/steam/run.sh
```

Steam's UI is its web helper (`steamwebhelper`, CEF 126), and it draws
with GL twice: its GPU process (Chromium's, ANGLE on GLX) rasterizes and
composites each page, and the browser process composites the pages into
its windows itself (`CCompositorGLThread`: an SDL3 window with a GLX
context; pages reach it by readback, `CChromePainterSharedBuffer`).
`guest.sh` gave Steam llvmpipe (`LIBGL_ALWAYS_SOFTWARE=1`), and the user
saw ~13 cores busy and scrolling lag in macwl-shell: 18 `llvmpipe-N`
threads in one process at ~71% each. With `STEAM_UI_GPU` (and the GPU on)
`guest.sh` leaves Steam macwl-run's `MESA_LOADER_DRIVER_OVERRIDE=zink`
instead: both draw with Zink on Venus (`webhelper_gpu.txt`: `ANGLE (Mesa,
zink Vulkan 1.4(Virtio-GPU Venus (Apple M5 Pro) ...), OpenGL 3.3)`).

That alone crash-looped the web helper: a new one every ~10 s, each
right after creating its main window, and no window. Valve's
`steamwebhelper.sh` sets `LIBGL_KOPPER_DISABLE=true` ("to get store
working properly") and sends the web helper's output to
`logs/steamwebhelper.log`, not Steam's. Three things, found with
`MACWL_FAULTS=1`, a trace on a RAM disk, and Steam's own `cefsimple` and
its libSDL3 (driven from Python with ctypes) in a macwl-run of their own:

1. **A NULL call in Mesa's GLX.** The browser process died at pc 0 from
   `libGLX_mesa.so+0x2df74`, `__glXQueryDrawable` asking the screen for
   `GLX_SWAP_INTERVAL_EXT` (SDL's `SDL_GL_GetSwapInterval`). Without
   kopper, GLX takes DRI3, and that had failed ("MESA-LOADER: failed to
   retrieve device information / glx: failed to create dri3 screen"), so
   Zink ran on drisw, whose screen has no swap interval to ask. A Mesa
   bug, but only reached through 2.
2. **The render node Xwayland sends lost what it was.** DRI3Open's
   answer is a render node Xwayland opens for the client and sends over
   the X socket. Ours is a `/dev/null` host fd standing in for state the
   guest fd's entry holds, so the client received `/dev/null`: device
   3:2, and libdrm's `drmGetDevice2` found nothing at
   `/sys/dev/char/3:2`. A render node now crosses a socket as a marker (a
   socket of our own, known by its identity) and arrives as the same node
   (`syscall/net.rs`, `render_nodes`; docs/gpu.md).
3. **Every dma-buf imported was the last one exported.** With DRI3 the
   page views drew the window's own earlier frames, offset by each view's
   position: the store showed copies of the window's header down to the
   bottom. PRIME imports find their blob by the fd's identity, which was
   `fstat`'s device and inode, and macOS gives every POSIX shm object 0
   for both. Now it's the shm object's name (`drm/virgl.rs`; docs/gpu.md).

Test `gbm_dma_bufs_between_processes` (`gpu/gbmshare.c`) covers 2 and 3.
With them, Steam runs with Valve's settings, unchanged: the store, the
library, menus (each a composer window of its own) and scrolling draw
right, and the web helper starts once. Kopper (`LIBGL_KOPPER_DISABLE`
taken out of Valve's script, tried once, with 2 but not 3) drew
everything too.

CPU (2026-11-28), headless (`MACWL_OUTPUT_SIZE`), release macwl-run, the
store page signed in: macwl-run's, the render server's and the
compositor's CPU time over 30 s, in cores. "Scrolling" is 15 wheel clicks
a second through XTest (60 down, 60 up), over the page:

| | llvmpipe | Zink on Venus |
|---|---|---|
| 1920x1200, idle | 0.56, 0.61 | 0.80, 0.86 |
| 1920x1200, scrolling | 8.95, 9.12 | 1.56, 1.61 |
| 3024x1890, idle | 0.33 | 1.09, 0.58 |
| 3024x1890, scrolling | 9.74 | 1.70 |

Scrolling takes about a sixth of the CPU. At rest it's about even, and
varies from run to run with what the page animates. The GPU's share is
the render server's (0.4 cores scrolling).

It has had a full-screen session since: on 2026-12-09, in the KDE session
on the display (docs/kde.md, "Steam"), and it was fine. There
`scripts/kde/steam.sh` gives Steam's UI the GPU by default
(`STEAM_UI_SOFTWARE=1` for llvmpipe). `scripts/steam/run.sh` still draws
it with llvmpipe unless given `STEAM_UI_GPU=1` (with `STEAM_GPU=1`). Video
in the store and a game's launch with the UI on the GPU haven't been
tried yet.

## FEX

Valve's FEX (the one Steam installs, `steamapps/common/FEX-Emu`) runs x86-64
programs under macwl-run, outside Steam for now: with Steam Linux Runtime
4.0's platform laid out as an x86 root (`steamroot.py mtree`, into
`$MACWL_STEAM/slr4-root`), `FEX bash -c ...` runs x86-64 bash, `uname -m`
(`x86_64`), `ls`, `cat`:

```sh
cd ~/Documents/macwayland-steam
HOME=$PWD/home MACWL_ENV_LD_LIBRARY_PATH=/usr/lib/macwl-mesa:/usr/lib/aarch64-linux-gnu \
  MACWL_ENV_FEX_ROOTFS=$PWD/slr4-root MACWL_ENV_FEX_APP_CONFIG_LOCATION=/tmp/fexhome/ \
  MACWL_ENV_FEX_APP_DATA_LOCATION=/tmp/fexhome/ \
  macwl-run --root root home/.local/share/Steam/steamapps/common/FEX-Emu/usr/bin/FEX \
  slr4-root/usr/bin/bash -c 'uname -m'
```

**FEX turns on hardware TSO**: it asks with `PR_GET_MEM_MODEL` and sets
`PR_SET_MEM_MODEL(TSO)`, which macwl-run grants (docs/d3dmetal-proton.md,
"TSO"). What it needed of the runtime:
- **ID registers read from user mode** (`MRS ID_AA64ISAR0_EL1` and the
  like): trapped, and emulated as Linux does (`HWCAP_CPUID`), with the
  CPU's values through Hypervisor.framework and what guests don't get
  (SVE, SME, MTE, pointer authentication) hidden. Test
  `id_registers_read_from_user_mode` (`guest/cpuid.c`).
- `personality` (Linux's domain, its flags kept), `getcpu`.
- **`openat2`** with `RESOLVE_IN_ROOT` (FEX opens what's in its x86 root
  so: absolute paths, absolute symlinks and `..` stay inside),
  `RESOLVE_BENEATH`, `RESOLVE_NO_SYMLINKS`. Test `openat2_resolves_in_root`.
- **`execveat`** (FEX starts the programs an x86 program execs with it).

Its unknown prctls (0x46455849, 0x63494e50: FEX's own, for kernels with its
patches; 0x4a, 0x42) answer EINVAL, which it takes. Next for games: Steam
runs a game through FEX's compatibility layer, which itself calls
`unshare(CLONE_NEWUSER | CLONE_NEWNS)`, inside pressure-vessel: the
namespaces under "What's left".

## Next steps

1. **FEX for x86-64 Linux games.** Valve's FEX runs under macwl-run
   (above); Steam installs it itself as the compatibility layer for x86
   games. Hardware TSO is there for it: a
   thread that asks with `prctl(PR_SET_MEM_MODEL)` runs with Apple's TSO
   bit (docs/d3dmetal-proton.md, "TSO"; test `tso_memory_model`). FEX
   also wants a 4 KiB page guest (ours) and an x86 rootfs.
2. **Valve's arm64 Proton with FEX for Windows games**: arm64 Wine with
   FEX's ARM64EC/WOW64 for the game's x86 code, DXVK and VKD3D-Proton on
   Venus (Vulkan through virglrenderer on KosmicKrisp, docs/gpu.md).
3. **Where Proton-D3DMetal fits** (ROADMAP "Target: Windows games",
   docs/d3dmetal-proton.md): the same arm64 Proton with DXVK and
   VKD3D-Proton replaced by proxy DLLs that send Direct3D to Apple's
   D3DMetal in a helper process. It's a second graphics path for the same
   Steam and Proton: Venus is the general one, D3DMetal the faster one for
   D3D11/12 where it works. Steam's compatibility tool list is where both
   plug in.
