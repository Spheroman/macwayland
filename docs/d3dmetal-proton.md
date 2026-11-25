# Windows games: Proton with D3DMetal for graphics

Status (2026-11-25): steps 0–3 done; step 3 on the Mac host so far (see
**Step 3**). Steps 0–2 (2026-11-01): D3DMetal runs in a plain Mac
process through d3dmetal-native, its frames reach macwl-compositor as
ordinary `wl_shm` buffers, and a Linux program under macwl-run drives it
through a command ring in shared memory (below). Depends on FEX running under
macwl-run (not started) for x86 games, but not for the graphics work.

## The goal

Open Steam in the macwayland session, pick **Proton-D3DMetal** in a game's
compatibility dropdown, and play it. Proton-D3DMetal is Valve's Proton with
one part swapped: DXVK and VKD3D-Proton (Direct3D on Vulkan) are replaced
by DLLs that tunnel the game's Direct3D calls out of the guest to Apple's
**D3DMetal** (the graphics part of the Game Porting Toolkit), which turns
them into Metal. Wine, FEX, Steam and the rest of Proton stay as they are.

Why not just use GPTK natively (CrossOver and the like)? For most games you
should. This is for what that path can't do or doesn't have: Proton's
per-game fixes, games whose anti-cheat supports Proton, and one environment
with the rest of the Linux apps. And why not DXVK on a Vulkan driver (ROADMAP
item 11)? That would also work, but it's two translations (D3D → Vulkan →
Metal) where D3DMetal is one, and Apple tunes D3DMetal for its GPUs.

## Shape

```
 Windows game (x86, emulated by FEX inside arm64 Wine)
   │  D3D11 / D3D12 / DXGI calls
   ▼
 proxy d3d11.dll, d3d12.dll, dxgi.dll (ARM64EC: native, not emulated)
   │  commands in a ring in shared memory
   ▼
 macwl-d3d: a Mac helper process, x86_64 under Rosetta
   │  the same calls, made for real
   ▼
 D3DMetal → Metal → shared texture (linear, in a shm fd)
   │  the fd, as a wl_shm buffer on the game's Wayland surface
   ▼
 macwl-compositor → macwl-shell
```

## D3DMetal, as found

- An x86_64-only Mach-O framework, so it needs Rosetta and can't be loaded
  into macwl-run (arm64, and Hypervisor.framework needs a native process).
  Hence the helper process.
- It exports the D3D entry points (`D3D11CreateDevice`, `D3D12CreateDevice`,
  `CreateDXGIFactory2`, `D3DCompile`, ...) with the **Windows x64 calling
  convention**, made to be called directly by Windows code in the same
  process (as GPTK's Wine does). Its structs are Windows' layouts. Windows
  on ARM64 lays its structs out the same way as x64, so the helper can
  mostly pass deserialized structs straight through, fixing up pointers.
- It reports `OpenExistingHeapFromAddress` (D3D12 heaps over memory you
  provide) and shared handles as unsupported.
- It expects a host: `GFXT_Initialize` takes an OS interface (instances,
  events, monitors, adapters, windows, registry, allocation) that GPTK's
  Wine provides. Without one it can't make a device.

### d3dmetal-native

[d3dmetal-native](https://github.com/utmapp/d3dmetal-native) (UTM's, MIT)
is that host for ordinary Mac processes: link it and the D3D entry points
work. On top of D3DMetal it adds what this design needs:

- pseudo-HWNDs for an `NSView` or a **caller-owned `CAMetalLayer`**, so
  swap chains can present into a layer we create offscreen;
- Win32-style events, waitable and exportable as fds (`dmn_event_dup_fd`);
- **cross-process sharing** of textures, buffers, fences and keyed mutexes
  through the standard D3D shared-handle APIs, which D3DMetal stubs out:
  a handle is a small struct whose one live resource is an fd, passed over
  a Unix socket;
- **`dmn_open_existing_heap_from_fd`**: a D3D12 heap over memory from an
  fd, the zero-copy path for upload heaps (see **Memory**);
- registry seeding and an executable-path override, so D3DMetal's per-app
  profiles match the game rather than the helper.

**Step 0, 2026-11-01** (M5 Pro, macOS 27, Rosetta; D3DMetal 3.0 as bundled
with UTM 5.0.8): built from source (`meson setup build --cross-file
build-macos-x86_64.txt`), its headless suite passes 51 of 55, and the
on-screen D3D11 triangle reads back right (`DMN_VALIDATE=1`). The failures:

- three fence tests whose harness forks without exec'ing: the child
  crashes ("crashed on child side of fork pre-exec"; Metal's shader
  compiler service isn't reachable across a bare fork). So **the helper is
  always a freshly exec'd process**, never a fork of one using Metal.
- `d3d12-atomic64`: 64-bit atomics (typed, groupshared and raw) give 0.
  The pipeline compiles; the results are wrong. Unreal Engine 5's Nanite
  needs these, so UE5 DX12 games may break with this D3DMetal.
- Licence: Apple's, and not redistributable. Proton-D3DMetal never ships
  it: d3dmetal-native loads it from wherever the user installed it
  (`D3DMETAL_FRAMEWORK_PATH`, or next to the library). The D3D headers
  come from mingw-w64/Wine, not GPTK. Nothing of D3DMetal goes in this repo.

## Pieces

### The helper (`macwl-d3d`)

A Mac program built for `x86_64-apple-darwin`, one per guest process that
creates a D3D device, linked with d3dmetal-native (which finds and loads
D3DMetal). It maps the shared ring and replays commands. Objects are named by IDs the guest allocates (so creating one
needn't wait for an answer); the helper keeps an ID → COM pointer table.

How a guest gets one: a guest starts a Mac program only by `execve`
(as a stand-in, `docs/processes.md` section 7), which isn't a helper it
can talk to, so something on the host does it. A
**broker** listens on a Unix socket, `$XDG_RUNTIME_DIR/macwl-d3d`, as the
compositor and the session bus do; each connection gets a fresh helper
(`posix_spawn`, never a fork of a process using Metal: see step 0) with the
connection as its socket. Guests already reach host sockets, so this needs
nothing from the runtime; the session script starts the broker. (The first
plan was a device file, `/dev/macwl-d3d`, whose `open` made macwl-run spawn
the helper. That ties the helper to the process rather than the session,
and can come later if it's worth it.)
The ring is a memfd passed over that socket: guest `MAP_SHARED` memory is a
host `mmap` (`crates/runtime/src/shared.rs`), so the helper maps the same
pages.

### The proxy DLLs

`d3d11.dll`, `d3d12.dll`, `d3d12core.dll`, `dxgi.dll` (and later `d3d9`,
`d3d10core`), exporting what DXVK and VKD3D-Proton export. Each COM object
is a proxy holding an ID; its methods write a command (method number, ID,
arguments, inline data) into the ring.

Built as **ARM64EC**: Valve's arm64 Proton runs arm64 Wine with FEX
emulating only the game's x86 code, and ARM64EC DLLs are native code that
emulated x64 code can call directly. So serializing the calls costs native
time. The same DLLs built for ARM64 run under plain arm64 Wine with
Windows-on-ARM test programs, so all of this can be developed and tested
before FEX works.

Most calls go one way: draws, state, copies, creates (with the ID chosen
up front). Calls whose answer the game needs wait for the helper: `Map` for
reading, queries (`GetData`), `CheckFeatureSupport`, `GetDesc`-type calls
not cached guest-side, `Present`'s throttling. Games make these far less
often than draws.

### The ring

Single producer per device context (D3D11's immediate context and each
deferred one; each D3D12 command list records into its own buffer, sent on
`ExecuteCommandLists`). Large inline data (initial data, `UpdateSubresource`
sources) goes in a separate arena in the same shared memory.

Waking the helper: it spins briefly after the ring empties (200 µs in the
probe), then sleeps on the socket; the guest only sends a KICK (one system
call, so a VM exit) when a flag in shared memory says the helper is asleep.
The helper says it's asleep and then looks at the ring once more; the guest
publishes and then looks at the flag; with sequentially consistent fences
on both sides one of them always sees the other. Waking the guest
for an answer: the helper can't wake a guest futex (guest futexes live in
the runtime), so the guest spins briefly on the answer slot, then blocks
reading the socket, which the helper writes to.

### Memory

The hard part, as for any API remoting.

- **D3D11 `Map` with `WRITE_DISCARD`/`NO_OVERWRITE`** (dynamic buffers,
  every frame): the guest writes into the arena; `Unmap` sends a copy that
  the helper does into its own mapping.
- **`Map` for reading**: waits; the helper copies into the arena.
- **D3D12 upload heaps** are mapped once and written for ever, with no
  `Unmap` to say when. The helper creates them over our shared memory:
  the guest's `ID3D12Device::CreateHeap` (and committed upload/readback
  resources, as placed resources on such a heap) becomes a memfd in the
  guest, sent to the helper, which makes the heap with
  `dmn_open_existing_heap_from_fd`. The game's mapped pointer is then the
  guest's own view of the pages D3DMetal reads: no copies. Fallbacks if
  that falls short (alignment, sizes, D3D11's dynamic resources):
  1. Share the helper's pages the other way: a Mach memory entry
     (`mach_make_memory_entry_64`) for D3DMetal's mapped pointer, mapped
     by macwl-run into guest physical memory as it does shared mappings.
  2. Track writes: a shadow copy write-protected in the guest's page
     tables (macwl-run owns them), copying only touched pages at
     `ExecuteCommandLists`. A fault per page per frame (~5 µs each) is
     too slow for big heaps without hardware dirty bits (FEAT_HAFDBS).

### Presenting

Simpler than it looked: on macOS, d3dmetal-native backs a shared texture
(`D3D11_RESOURCE_MISC_SHARED`, or a D3D12 shared heap) with a **linear
image in a shared-memory fd**, and its handle says where (`dxn_shared_texture`:
fd, offset, row pitch). That is exactly a `wl_shm` buffer. So the helper
renders into shared textures, the fds go to the guest, and Wine's Wayland
driver attaches them as ordinary `wl_shm` buffers: no private protocol, no
IOSurfaces, and the compositor needs nothing new.

The proxy forwards swap chain calls; in the helper the swap chain's back
buffers are shared textures (or are copied into some at `Present`, one GPU
blit, as d3dmetal-native's own present path does). `Present` waits for the
GPU (a fence; the step 1 probe uses an event query), then tells the guest
which buffer to attach; `wl_buffer.release` returns it.

The shell draws `wl_shm` buffers where they are (ROADMAP, Compositor): it
maps the pool, wraps it in an `MTLBuffer` and samples a linear texture over
it, so a game's frame goes from D3DMetal's render target to the screen
with no CPU copies at all. Buffers come back once the GPU is done with
them, so a swap chain wants three: one on screen, one the GPU may still be
reading, one to draw in.

**Step 1, 2026-11-01** (`experiments/d3d-wayland`, not in the repo): an
x86_64 D3D11 program renders a spinning triangle into two shared textures
through d3dmetal-native and sends their fds over a Unix socket; an arm64
Wayland client (from `hello-client`) wraps them as `wl_shm` buffers, asks
for a frame on each frame callback, attaches it, and returns releases.
The headless compositor's dumps show the triangle, rotated as expected by
the last frame; 240 frames in 2.5 s, paced by the compositor's frame
callbacks (95 fps headless), at 640×480 (pitch 2560, offset 0).

### Packaging

A fork of Proton with the DLLs swapped, as a Steam compatibility tool: a
directory in `compatibilitytools.d/` with `compatibilitytool.vdf`,
`toolmanifest.vdf` and the `proton` script, which copies our DLLs into the
prefix instead of DXVK's and VKD3D-Proton's. The manifest doesn't ask for
the Steam Linux Runtime container (pressure-vessel needs namespaces, which
macwl-run doesn't have); libraries come from the guest root.

### A frontend

- **Mac Steam doesn't work:** it has no Steam Play (no compatibility
  tools), a passed-through Mac program leaves the session, and a game's
  `steam_api.dll` needs Proton's `lsteamclient`, which talks to the Linux
  client.
- **First:** no Steam UI. steamcmd downloads Windows builds
  (`+@sSteamCmdForcePlatformType windows`), umu-launcher runs them with
  Proton-D3DMetal. DRM-free games only.
- **Eventually:** Linux Steam under FEX in the session, with the dropdown.
  steamwebhelper is Chromium, so it's heavy, but Valve is making the Linux
  client run on arm64 with FEX already.

## Steps

0. **Probe** (done, 2026-11-01): D3DMetal works without Wine through
   d3dmetal-native; see above.
1. **On screen** (done, 2026-11-01): D3D11 frames from an x86_64 producer
   in an arm64 Wayland client's window, as `wl_shm` buffers over shared
   textures; see **Presenting**.
2. **The tunnel, without Wine** (done, 2026-11-01): the broker, the ring,
   and a D3D12 heap over a guest memfd; see **Step 2** below.
3. **Proxy DLLs, D3D11** (done on the Mac host, 2026-11-25): x86-64 PE
   DLLs, since Steam's Proton is x86-64; see **Step 3**. Next for it:
   the same DLLs in Proton under FEX in macwl.
4. **FEX** (its own track): x86-64 Linux programs, then arm64 Wine with
   FEX for x86 Windows code.
5. **Proton-D3DMetal.** The Proton fork; a DRM-free DX11 game through umu.
6. **D3D12.** Upload heaps per Memory; command lists.
7. **Steam** under FEX, with Proton-D3DMetal in the dropdown.

Steps 1–3 and 4 are independent.

## Step 2, 2026-11-01

`experiments/d3d-wayland` (not in the repo): `d3d-helper` (x86_64, as in
**The helper**, with `--broker`) and `d3d-wayland`, a Rust client built
both for macOS and for aarch64-linux-musl. The client sends the ring (a
64 KiB memfd), gets the helper's two shared textures as `wl_shm` buffers,
then:

- **Pings** through the ring (a command, an answer on the socket). From the
  Linux client under macwl-run: **6.4 µs** median while the helper is awake
  (5.1 µs from a Mac client), 71 µs when it sleeps and needs a KICK.
- **The D3D12 heap test.** The client writes 4 KiB into its memfd and sends
  it; the helper makes an UPLOAD heap over [0, 64K) and a READBACK heap
  over [64K, 128K) with `dmn_open_existing_heap_from_fd`, places a buffer
  on each, and the GPU copies one to the other. The client finds its bytes
  in the second half, all 4096 right: the GPU reads and writes guest
  memory directly.
- **240 frames** of the triangle (DRAW and RELEASE commands; FRAME answers
  on the socket) at 110 fps, paced by the headless compositor; the dumps
  match the Mac client's.

At ~9 ms between frames the helper falls asleep each time, so nearly every
command needed a KICK (533 for 2531 commands). A game submits continuously
and would keep it awake; tuning the spin (or spinning only while frames
are in flight) is for when there's real traffic to measure.

## Step 3, 2026-11-25

What Steam does on arm64 changed the plan: it installs the **x86-64** Proton
and runs all of it, Wine included, under FEX (docs/steam.md). So the proxy
DLLs are **x86-64 PE**, built with mingw, and talk to the helper from pure
PE code, with no Wine unixlib and no Wine source tree. They load into the
Proton Steam installs as they are; their serialization runs emulated, which
an ARM64EC build in an arm64 Proton would avoid later.

Code: `experiments/d3d-proxy` (not in the repo, like steps 1–2): a
generator reads mingw-w64's d3d11/dxgi IDL (90 interfaces, 383 methods;
258 forwarded as generated, 154 hand-written, 81 stubs that log once),
`mwd_d3d.dll` with `d3d11.dll` and `dxgi.dll` forwarding to it, and the
helper `mwd-helper` (x86_64, d3dmetal-native, D3DMetal 4.0b3 from GPTK 4.0
beta 3).

- **Transport**: Wine has no Winsock AF_UNIX (WSAEAFNOSUPPORT; upstream
  neither), so the proxy reaches the broker over TCP on 127.0.0.1 with a
  token the broker writes next to its socket (`$MWD_SOCKET.tcp`, 0600).
  The ring is a file under `/tmp` (`Z:\tmp\…`), mapped by the game with
  CreateFileMapping (Wine maps writable shared views `MAP_SHARED`) and by
  the helper, which unlinks it.
- **Presenting**: the swap chain lives in the guest; the helper opens
  textures over slots of a second shared file (d3dmetal-native's shared
  texture import, with our fd), so D3DMetal renders into the guest's
  pages, and the guest copies the frame to the window with
  `StretchDIBits`. Zero-copy Wayland comes later.
- **Results**, in Whisky's x86_64 Wine under Rosetta on the M5 Pro: a
  ping through the ring takes 0.5 µs awake, 90 µs when the helper must be
  woken (a Winsock `send`, a wineserver round trip); a triangle shows in
  its window; an 8-test D3D11 suite passes (textures, every Map mode,
  queries, deferred contexts, compute, swap chain resize and fullscreen).
- **Throughput**, 10k draws a frame at 1280×720, offscreen:

  | Per draw | Whisky's D3DMetal (in process) | Proxy |
  |---|---|---|
  | Map a constant buffer + Draw | 676–776 fps | 566–619 fps |
  | UpdateSubresource + Draw | 655–729 | 545–610 |
  | + 4 redundant state sets | 626–629 | 567–585 |
  | Draw only | 1373–1377 | 1061–1302 |

  The game's thread spends no more time submitting than in process; the
  limit is the helper's one thread (about 90 ns a command, against 40 ns
  for D3DMetal called directly). Filtering redundant state in the guest
  and publishing the ring in batches got it there.
- **D3DMetal 4.0b3**: `d3d12-atomic64` still fails as with 3.0 (64-bit
  atomics give 0). No timestamp or pipeline-statistics queries.

**In macwl** (2026-11-25): the same DLLs, unchanged, in Steam's x86-64 Proton
under FEX in `macwl-run`, inside the Steam Linux Runtime container, with the
broker on the host (`mwd-helper --broker /tmp/mwd-macwl/sock`;
`MWD_SOCKET` and `WINEDLLOVERRIDES=d3d11,dxgi=n,b` in the game's
environment). TCP to 127.0.0.1 and the shared files in `/tmp` work as they
are. The triangle renders (read back through GDI), and at 1280×720:

| | Whisky's D3DMetal (in process, Mac) | Proxy, Mac host | Proxy, macwl (Proton + FEX) |
|---|---|---|---|
| 10k draws, Map + Draw, offscreen | 676–776 fps | 566–619 | 480–502 |
| 10k draws, Draw only, offscreen | 1373–1377 | 1061–1302 | 1019 |
| 1k draws, Map + Draw, offscreen | 4330 | 3278 | 2992 |
| 10k draws, Map + Draw, presented | 120 (display-paced) | 516–544 | 421 |
| 10 draws, presented | 120 (display-paced) | 2300–4000 (640×480) | 1444 |

So FEX's emulation of the game's side costs 10–20% here; presenting
through GDI, winex11 and Xwayland (MIT-SHM) costs about 0.2 ms a frame.
"Presented" in macwl is to the headless compositor. One trap on the way:
System V shared memory belongs to one `macwl-run` (its processes share
it, another `macwl-run`'s don't), so an X client started in a second
`macwl-run` against the first one's Xwayland can't use MIT-SHM, and Wine
then waits ~250 ms a frame for the image. Games started by Steam are in
Steam's `macwl-run`.

**A game: Blue Prince** (2026-11-25; Unity, Direct3D 11, x86-64 Windows
build), through Steam's x86-64 Proton under FEX, with the three DLLs in its
directory and `-force-d3d11`. It loads (about three minutes with a release
`macwl-run`) and draws its main menu, the 3D scene and all, as the Mac
build does. On the way: Wine reads PE sections whole, and UnityPlayer's
`.text` past 16 MiB came out zeroed until `read` and `pread` of regular
files did too (in the runtime); the proxy took a NULL blend factor in
`OMSetBlendState` ({1,1,1,1}, as D3D11 says) and kept a blob across the
ring's wrap (PAD) for the command that uses it.

At the menu, 1920×1200 (the Xwayland screen), on the M5 Pro:

| | fps | per frame |
|---|---|---|
| Proxy in macwl, sync interval 1 (paced to 60 by the proxy) | 60 | helper 0.2 ms, GDI 0.2–0.6 ms |
| Proxy in macwl, `MWD_NOVSYNC=1` (sync interval ignored) | 210–256 | the same |
| Mac build (Unity on Metal), its own window, 1800×1130 | 120 (the display's) | GPU 4.83 ms (Metal HUD, median; p95 4.89) |

The Mac build's GPU time puts it at about 200 fps unpaced, so the Windows
build through D3DMetal, Proton, FEX and the proxy draws the menu about as
fast, at a slightly larger size. Not the same measure (presents per
second, against GPU time at the display's pace), and the menu is light:
play is untried (headless runs have no input). CPU at 60 fps: `macwl-run`
(the game's threads under FEX) 1.0–1.15 cores, the helper 0.14, the
compositor 0.22–0.25; the Mac build at 120 fps, 0.43.

Running unpaced found a runtime bug: after one to five minutes every
`epoll_wait` of wineserver's said EBADF, and no client's request was
answered again (fixed: parked waits' dups; docs/steam.md, Deadlock, which
stopped the same way). Unpaced for 15 minutes since, it doesn't stop.
`MWD_NOVSYNC=1` (the proxy's) ignores the sync interval; `MWD_DEBUG=1`
logs the frame rate every 60 presents (`OutputDebugString`, in Proton's
log).

## Tests

- The helper replays recorded command streams (a test program's capture)
  and compares read-back pixels with a reference, so most of it is tested
  without Wine.
- Headless compositor screenshots, as for the other clients, for
  presenting.
- Test programs (C, built for Windows ARM64 with llvm-mingw) under arm64
  Wine: device creation, every map mode, queries, a deferred context,
  resizing the window.
- No D3DMetal in CI or the repo: tests that need it skip when it isn't
  installed.

## Open questions

- **TSO.** Answered (2026-11-24): yes. FEX needs x86's memory ordering,
  and Apple's cores have a hardware mode for it (`ACTLR_EL1.EnTSO`, bit
  1; Rosetta uses it). Hypervisor.framework exposes that bit and nothing
  else of the register: `HV_SYS_REG_ACTLR_EL1` (0xc081, macOS 15+,
  documented in the SDK's `hv_vcpu_types.h`). On the M5 Pro it sticks
  when read back, and it works: a message-passing litmus test
  (`crates/runtime/guest/tso.c`: one thread stores data then flag, the
  other loads flag then data) sees the data older than the flag in
  ~40% of 400M reads without it and in none with it. macwl-run gives it
  to a thread that asks with Asahi Linux's prctl, which FEX already
  uses there: `PR_SET_MEM_MODEL` (0x4d4d444c) with
  `PR_SET_MEM_MODEL_TSO`, `PR_GET_MEM_MODEL` (0x6d4d444c); per thread,
  inherited by `clone` and `fork`, the default again after `execve`
  (`linux_abi::mem_model`; the core sets the vCPU's bit whenever the
  thread it runs wants another model). Opt-in only: a program that
  doesn't ask runs as before. `MACWL_TSO=1` gives every thread TSO,
  `MACWL_TSO=0` takes the prctl away. Test `tso_memory_model`. So FEX
  under macwl-run can run x86 code without a barrier at each access,
  as on Asahi.
- Pacing for real games: the waitable object and `Present`'s sync
  interval against the compositor's frame callbacks.
- 64-bit atomics (step 0): a D3DMetal bug or an M5 one, and whether a
  newer GPTK fixes it.
- Whether guest memfds meet `dmn_open_existing_heap_from_fd`'s needs
  (alignment, the heap sizes games ask for).
- One helper per device or per process; what happens when the helper dies
  (device removed, as on Windows).
- Proxy DLLs in C++ (COM vtables come naturally) or Rust.
- Rosetta's future: Apple has said it will be cut back after macOS 27,
  possibly keeping what games need. D3DMetal itself is x86_64 only today.
