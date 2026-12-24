# GPU: Vulkan through Venus, GL through Zink

Status: steps 1 to 4 done (2026-11-14, below; step 4's latency within
its target, to confirm on an idle machine): Linux Vulkan and GLES
programs under macwl-run draw on the Mac's GPU through the runtime's own
render node. Step 5 under way (2026-11-24, "Real apps"): GTK 4 (GL and
Vulkan renderers) and Firefox (WebRender, WebGL) draw on the GPU. ROADMAP item 11. Costs below are still estimates from measured ones (`docs/processes.md`,
`docs/mn-threads.md`, `docs/d3dmetal-proton.md`). Worked out with a
second model as design partner, against Mesa main (`c9ce420e`,
2026-11-14) and upstream virglrenderer (`01637fc`, 2026-11-11).

## The goal

Linux apps that draw with Vulkan, GL or GLES do it on the Mac's GPU, and
their frames reach macwl-compositor with latency comparable to a native
CAMetalLayer app. Software rendering (llvmpipe, cairo, WebRender's
software path) is what they get today.

Who needs it, from the targets:

- **GL/GLES**: Firefox and Zen (WebRender), GTK 4's GL renderer, nested
  Hyprland (GLES 3 over EGL, expects GBM and dmabufs), Gazebo's Ogre2 (GL
  3.3 core, or its experimental Vulkan backend).
- **Vulkan**: DXVK and VKD3D-Proton (beside D3DMetal, `docs/d3dmetal-proton.md`,
  which stays a separate path), games, and Zink itself.

## Decisions

- **The guest runs stock Mesa**: Venus for Vulkan, Zink on Venus for GL
  and GLES, Mesa's own WSI, EGL and GBM. Nothing patched in the guest, so
  any distribution's (or nixpkgs') Mesa works under `--root` and on the
  host root.
- **The runtime is a virtio-gpu kernel driver**: `/dev/dri/renderD128`
  with the virtio-gpu DRM uapi (Venus context type, blob resources,
  execbuffer, DRM syncobjs, sync_files, PRIME export, dma-buf sync
  ioctls). No Metal in `macwl-run`, ever.
- **The host side is virglrenderer's Venus renderer on KosmicKrisp**, in a
  helper process of its own (`macwl-gpu`), never in the host.
- **Frames are linear textures over shm**, offered to the compositor as
  `zwp_linux_dmabuf_v1` buffers with the LINEAR modifier, whose fds are
  shm objects: the zero-copy path the shell already has for `wl_shm`
  (`newBufferWithBytesNoCopy`), under the protocol Mesa speaks.
  IOSurfaces only if measuring says so.
- **Venus waits for rendering before it commits**, in its present thread,
  so the compositor needs no fences. No explicit sync protocol.

### Rejected

- **A split Metal driver** (the ROADMAP's first sentence for item 11:
  KosmicKrisp in the guest, its Metal bridge remoted to the host). The
  bridge is small (`src/kosmickrisp/bridge/`, ~170 functions, already
  stubbed on non-Darwin), but it's an internal, unversioned API we'd
  re-sync alone on every Mesa release; it has synchronous returns on
  creation paths (`mtl_buffer_get_gpu_address`,
  `mtl_texture_get_gpu_resource_id`) and host-to-guest callbacks; it does
  nothing for GBM and dmabufs; and every guest root would need our Mesa.
  Where state tracking runs doesn't change latency: guest code runs at
  native speed, and what costs is synchronous round trips, which the
  transport decides. Kept as the fallback if spike 2 shows Venus's
  overhead is the bottleneck. (A community project's numbers, below,
  suggest a remoted thin Metal layer does work.)
- **MoltenVK as the host driver**: no transform feedback (MoltenVK issue
  #1588, open) and no geometry shaders that we could find (not in 1.4.x's
  release notes; steamac reports tessellation plus geometry pipelines
  failing), both of which Zink needs for desktop GL.
- **virgl (GL remoting)**: needs host GL, and the Mac's is 4.1 and
  deprecated.
- **ANGLE split or remoted**: GLES only, and a second remoting project.
- **The host side inside `macwl-run`**: Metal aborts the process on
  misuse, and one host runs a whole session, so one bad guest would end
  every Linux process in it. A Metal-using process also mustn't fork. What
  in-process would have given (waking guest futexes, mapping GPU memory
  into the guest) a helper gets for a hop of ~10 µs, or doesn't need (all
  mappable GPU memory is shm, below).
- **Explicit sync (`wp_linux_drm_syncobj_v1`)**: Venus can't use it
  (`wsi_device_supports_explicit_sync`, `wsi_common.c`, wants
  timeline-semaphore OPAQUE_FD export; Venus exports SYNC_FD only,
  `vn_physical_device.c`), and doesn't need it.

## Shape

```
 Linux app
   │  Vulkan / GL / GLES / EGL / GBM
   ▼
 Mesa in the guest: Venus (+ Zink), WSI
   │  Vulkan commands in Venus's ring (a blob in shm);
   │  virtio-gpu ioctls on /dev/dri/renderD128
   ▼
 macwl-run: the virtio-gpu "kernel": contexts, blobs (shm objects),
   │  syncobjs, sync_files, execbuffer → the helper
   │  a Unix socket per context, the ring and blobs as shm
   ▼
 macwl-gpu (a Mac process, posix_spawn'd per context):
   virglrenderer's Venus renderer → KosmicKrisp → Metal
   │  frames: linear MTLTextures over shm blobs
   ▼
 macwl-compositor (linux-dmabuf, LINEAR over shm) → macwl-shell
```

## Pieces

### Guest: stock Mesa

Venus finds the render node, checks `VIRTGPU_PARAM_*` and the context
type, and runs. Zink loads on top for GL (`MESA_LOADER_DRIVER_OVERRIDE=zink`
if it doesn't pick itself). Mesa's docs still call Zink on macOS
experimental; this is spike 1's main question.

For the first milestone Venus also has a **vtest** transport
(`VN_DEBUG=vtest`, `vn_renderer_vtest.c`): a Unix socket and memfds to
virglrenderer's vtest server. That needs nothing new from the runtime,
but the server needs porting to the Mac: upstream builds `vtest/` only
with vrend, the GL renderer (`meson.build`: `if with_vrend and not
with_host_windows`), and `vtest_shm.c` makes its shm with
`memfd_create`. Not tried.

### `macwl-run`: the virtio-gpu node

A device file in the runtime (as `/dev/ptmx` is), implementing what
Venus and Mesa's DRM WSI use:

- **Params and contexts**: `GETPARAM` (3D features, blob, context init,
  `BLOB_ALIGNMENT` = 16384), `GET_CAPS` (Venus's capset, from the
  helper), `CONTEXT_INIT` with the Venus context type and its rings. A
  context is a helper: the node's first context in a process asks the
  broker for one.
- **Blobs**: the helper allocates the memory, not the runtime: Venus's
  ring and reply shmems (`vkr_context_create_resource_from_shm`,
  `vkr_context.c`) and host-visible device memory at `vkAllocateMemory`
  (`vkr_shm_alloc`, `vkr_device_memory.c`), each an anonymous host file.
  So `RESOURCE_CREATE_BLOB` is a round trip: the helper returns the fd,
  the runtime adopts it as an shm object (`shared.rs` maps it into guest
  physical memory; the compositor can map the same fd) and returns a GEM
  handle; `MAP` gives the offset to `mmap` the node at. These files have
  no shm header, so `shared.rs` takes them as objects of its own
  (`OWN_OBJECT`): futexes in them and windows shared between processes
  need a key for them (the blob's id, say). The other direction, the
  runtime's fd to the helper, is only for imports (`PRIME_FD_TO_HANDLE`,
  `vkr_context_import_resource_from_shm`). Guest-side Venus rounds sizes
  to the reported alignment (`vn_renderer_virtgpu.c`); 16 KiB is the host
  page, so a blob is a whole number of host pages and a window of its
  own.
- **PRIME**: `PRIME_HANDLE_TO_FD` gives the shm fd itself (the "dmabuf");
  `FD_TO_HANDLE` takes one back. Only exported images hold fds; other
  blobs are GEM handles, and the runtime and helper can close their fds
  once mapped.
- **dma-buf sync**: `DMA_BUF_IOCTL_EXPORT_SYNC_FILE` on such an fd returns
  a sync_file already signalled (nothing we know of writes it but the
  GPU, whose writes Venus waits for itself); `IMPORT_SYNC_FILE` accepts it
  and keeps it with the object, for clients that attach dmabufs without
  WSI (below). **Both must succeed**: if either fails,
  `wsi_drm_check_dma_buf_sync_file_import_export` (`wsi_common_drm.c`)
  turns the present semaphore off, nobody waits for rendering, and frames
  tear without a word.
- **Execbuffer**: `EXECBUFFER` with `ring_idx` and `out_syncobjs` (Venus's
  `virtgpu_submit`) passes the command (usually a ring notify) to the
  helper and makes a context fence on that ring; the helper's answer
  retires it.
- **Syncobjs**, with timelines (the 6.6+ uapi: `SYNCOBJ_CREATE`,
  `TIMELINE_WAIT` with `WAIT_FOR_SUBMIT`, `TIMELINE_SIGNAL`, `TRANSFER`,
  `QUERY`, sync_file import and export), and **sync_files** as fds `poll`
  and `epoll` watch (the eventfd machinery on kqueue). With timeline
  syncobjs, `vn_WaitForFences` and `vn_WaitSemaphores` (`vn_sync.c`) block
  in the runtime (`virtgpu_wait` → `timeline_wait`), as a futex does;
  without them Venus falls back on polling sync_files
  (`vn_renderer_sim_syncobj.c`). Real ones from the start.

### `macwl-gpu`: the helper

virglrenderer's render server and its Venus renderer, linked with
KosmicKrisp (Mesa 26.2+, Vulkan 1.4 conformant, macOS 26+ and Metal 4;
geometry shaders only from Mesa main, step 1).
Upstream virglrenderer already has what macOS needs:

- workers are `posix_spawn`'d per context, never forked (`render_worker.c`:
  a fork inherits stale XPC connections), which is also the rule here;
- host-visible memory is POSIX shm imported with
  `VK_EXT_external_memory_host` (`vkr_device_memory.c`, `vkr_shm_alloc`);
- the memory layout below (`mem_type_spoof`);
- `VK_KHR_external_memory_fd`, which the guest requires, injected
  (`vkr_physical_device.c`).

How a context gets a helper: virglrenderer's render server is the broker
(started by the session script, listening on a Unix socket, as the D3DMetal
broker does), and it `posix_spawn`s a worker per context, upstream's
model; there's no second spawner of ours. The runtime, not the guest,
connects, at each `CONTEXT_INIT`. A context's socket carries execbuffers
one way and retired fences the other; Venus's own ring (a blob) carries
the Vulkan commands.

If a worker dies (Metal aborts on misuse: the reason it's a process of
its own), the runtime fails the context's ioctls and signals every
pending syncobj point and sync_file of it with an error, so waiters
return (`VK_ERROR_DEVICE_LOST`) rather than hanging until Venus's
watchdog aborts the guest process (it checks the ring's ALIVE bit about
every 3.5 s, `vn_relax`).

Gaps to fill in virglrenderer (patches, upstreamable), since KosmicKrisp
lacks them and the guest's WSI needs them:

| Extension | Without it | Fill |
|---|---|---|
| `VK_EXT_external_memory_dma_buf` | the guest WSI takes its software path (`use_sw_device`, `vn_wsi.c`): a GPU blit and a full-frame copy into `wl_shm` (`WSI_WL_BUFFER_SHM_MEMCPY`, `wsi_common_wayland.c`; 16 MB a frame at 2560×1600, ~1.5–3 ms) | advertised; a "dmabuf" is the blob's shm fd |
| `VK_EXT_image_drm_format_modifier` | the same | LINEAR only: a linear texture over the blob's buffer |
| `VK_EXT_queue_family_foreign` | the same | advertised; ownership transfers are no-ops on one GPU |

(A community project running DXVK over Venus on KosmicKrisp, steamac,
reports patching the LINEAR modifier, shm imported as host memory, 16 KiB
blob alignment and fence signalling: the same list. Unverified.)

### The compositor

`zwp_linux_dmabuf_v1`, advertising the formats the shell can sample with
the LINEAR modifier only; a buffer's single plane is an shm fd, which the
shell maps and draws exactly as a `wl_shm` buffer (wrapped as an
`MTLBuffer`, a linear texture over it). Stride and offset must meet the
GPU's linear-texture alignment; the helper allocates them so. Nothing
else changes: buffers arrive finished.

## Memory

Guest private memory is 4 KiB frames, not contiguous in host memory, so
the GPU can't use it; only shm can be both the guest's and Metal's. That
turns out not to matter: apps reach device memory only through pointers
the driver hands out, and the driver's are shm.

- **Memory types**: KosmicKrisp has one (DEVICE_LOCAL | HOST_VISIBLE, an
  MTLHeap). virglrenderer's spoof splits it as a discrete GPU would: type
  0 DEVICE_LOCAL (an MTLHeap in the helper, never mapped), type 1
  HOST_VISIBLE (shm, imported into Metal with no copy, mapped into the
  guest as a shared window). Same physical memory either way.
- **The hole**: the spoof offers images type 1 too
  (`vkr_physical_device.h`, `(bits << 1) | 1`), but KosmicKrisp's host
  import is for buffers only (`kk_device_memory.c`). Mask type 1 out of
  non-linear images' `memoryTypeBits` (`vkr_image.c`, a few lines).
- **Cost of the split**: texture uploads are GPU copies on any driver
  (optimal-tiled images can't be written through a mapping). What a UMA-
  aware app loses is skipping staging for buffers: here it writes type 1
  directly or pays a memcpy, no GPU work. Not checked: which Zink and DXVK
  pick with this layout.
- **Counts**: one blob per `VkDeviceMemory`, made when first mapped or
  exported (`vn_device_memory.c`); apps suballocate, so tens to hundreds
  per process (estimate), each a shared window (map + unmap 0.5 µs).

## Sync and presenting

Venus owns the wait before commit (`has_implicit_fencing = false`,
`vn_renderer_virtgpu.c`, then set from drirc's `venus_implicit_fencing`,
default false, in `vn_instance.c`; a guest drirc turning it on would
remove the wait): `vkQueuePresentKHR` goes to a present thread
per queue (`vn_wsi_present_async`); common WSI exports the present
semaphore as a sync_file for the dmabuf (`wsi_signal_dma_buf_from_semaphore`),
which Venus waits on (`vn_GetSemaphoreFdKHR` → `vn_wsi_sync_wait`), and
then WSI commits. End to end:

1. The app submits: Venus writes the ring; the helper's ring thread
   decodes and submits to KosmicKrisp; an execbuffer with an out-syncobj
   asks for a fence.
2. Metal finishes; the helper's per-queue sync thread (`vkr_queue.c`,
   `WaitForFences` then `retire_fence`) tells `macwl-run` on its socket.
3. The runtime signals the syncobj point; the present thread's wait
   returns.
4. WSI commits; the compositor draws a finished buffer.

GL clients present the same way: Zink's kopper presents through Venus's
WSI, so they get the same wait (not checked in Zink's source yet).

Clients that attach dmabufs without WSI (nested Hyprland through GBM,
Firefox's textures between its processes) get no such wait, as Venus on
Linux doesn't either. If one tears, the runtime has the fence it imported
for the object (`IMPORT_SYNC_FILE`) and the compositor can be made to
wait on it.

(Since 2026-11-18 the compositor does: macwl-run sets
`venus_implicit_fencing=true`, so step 3's wait is gone and the shell
waits instead. See "Implicit fencing" below.)

## Costs (estimates, at 120 Hz)

| | |
|---|---|
| Recording and submitting | ring writes, no round trips; decoding runs on another core |
| Calls that wait for the host (creation, queries) | 6.4 µs each (the D3DMetal ring's measured round trip); Venus caches most |
| The host ring asleep | +71 µs once (measured KICK); its idle timeout is 1 ms (`VN_RING_IDLE_TIMEOUT_NS`), so at 120 fps a frame's first command pays it |
| Fence to waiter | 15–25 µs: Metal's completion → sync thread → socket → runtime → guest task |
| Commit | 20–50 µs: a few system calls (0.73 µs each) and the compositor's wake |
| Compositing | one GPU pass, as for `wl_shm` today (the shell matches native: 5.3–6.9 ms p50 against 6.2) |

Against a native CAMetalLayer app: ~0.1–0.3 ms of CPU and under 1 ms of
GPU. The real cost is phase: a native app presents inside its command
buffer, here a frame is finished, committed and then composited, so a
frame that would have made vblank by under ~1 ms slips one. Expect p50 as
native and p90 worse by a fraction of a frame. If spike 3 says that
matters: a client's buffer as the shell's layer contents for a full-screen
client (no composite pass), or GPU-side ordering across processes with
`MTLSharedEvent`.

Venus still polls in a few places (`vn_relax`, `vn_common.c`: 255 yields
then sleeps from 160 µs, doubling, while waiting for a ring reply; 15
yields for ring space, legacy semaphores and queries with WAIT). Replies
come in 6.4 µs, well inside the yields. Our `sched_yield` returns at once
(`linux-abi`: `Ok(0)`), so a spin costs 0.73 µs a yield, but it also never
gives the CPU to another task: with more tasks than CPUs a spinning
Venus thread holds a vCPU for up to ~190 µs. `sched_yield` should yield to
a ready task (`docs/mn-threads.md`'s scheduler has the queue), but only
when one is waiting and no CPU is idle, so the usual reply wait stays
0.73 µs a spin; once it yields, a reply wait can stretch to the other
task's slice (3 ms base), as on Linux: step 3 measures it. The helper
spins too: a thread per ring for 1 ms after each burst (`vkr_ring_relax`,
`vkr_ring.c`), a core's worth while a client draws.

Shader compiles are the same whatever the design: steamac reports 50–100
ms per pipeline the first time, ~1 ms from Metal's cache.

## Risks

1. Zink over Venus over KosmicKrisp: GL 3.3 and GLES 3.1 with our
   transform feedback patch (below; 2.1 and 2.0 without), correctness
   beyond gears untested. Decides Firefox, GTK 4 and Gazebo.
2. virglrenderer's macOS support: young; its dmabuf assumptions (the vtest
   port was small: step 1).
3. The memory layout: the image hole, and Metal with many NoCopy buffers.
4. Linear textures as render targets on a tile-based GPU (no lossless
   compression); a blit to linear may be faster.
5. Pacing: FIFO presents against frame callbacks; `wp_presentation`,
   `fifo-v1` and `commit-timing` in the compositor.
6. macOS 27 and Metal 4 churn (KosmicKrisp tracks workarounds per beta).

## Steps

1. **Does it stand up (vtest)?** Stock nixpkgs Mesa with `VN_DEBUG=vtest`
   under macwl-run, against virglrenderer's vtest server on KosmicKrisp,
   natively on the Mac (ported first: see Risks, 2). Presenting is the software path
   (copies); fine for now.
   Pass: `vulkaninfo` says Vulkan 1.3 or later; a dEQP-VK smoke and
   pipeline subset passes at 99% or better; Zink says GL 3.3 core and GLES
   3.0 or better; a GLES client's pixels are right in the headless
   compositor; an image bound to type 1 works or is masked out.
   Fail: blob memory needs what KosmicKrisp can't do, or Zink is far
   short: prototype the split driver on KosmicKrisp's bridge stubs.
2. **The virtio-gpu node** in the runtime: contexts, blobs, execbuffer,
   timeline syncobjs, sync_files, PRIME, the dma-buf sync ioctls; the
   render server as broker. Done (below).
   Pass: Mesa logs no failed sync-file export; a deliberately slow frame
   never shows half drawn in headless dumps; `vkWaitForFences` wakes in
   under 30 µs p50 with no `nanosleep` under `MACWL_STRACE`; killing the
   worker mid-frame gets the guest `VK_ERROR_DEVICE_LOST` within a frame,
   not a hang.
3. **Overhead**: one benchmark (vkoverhead or a 10,000-draw scene, and one
   fill-bound scene) through the guest and natively on KosmicKrisp. Done
   (below): 91–95% draw-bound, 95–100% GPU-bound.
   Pass: 85% of native or better draw-bound, 95% GPU-bound; fence wake p50
   under 30 µs, p99 under 150 µs; no system calls per frame but present's.
   Fail: the case for the split driver.
4. **Zero-copy presenting**: the three extensions in virglrenderer,
   linux-dmabuf in the compositor. Done (below; one extension was
   enough), latency ~1.5–2 ms over native. Key press to colour change from a guest
   Vulkan app on the `presentedTime` harness, against `native-probe metal
   --no-capture`.
   Pass: p50 within 1 ms and p90 within 2 ms of native (6.2 / 10.5 ms).
   Compare rendering to linear, a blit to linear, and an IOSurface as the
   layer's contents.
   Fail: IOSurfaces over a Mach-port channel to the shell, and
   `MTLSharedEvent` ordering.
5. **Apps**: GTK 4's GL renderer, Firefox with WebRender on GL, Gazebo
   (GL, then `--render-engine-api-backend vulkan`), DXVK. GTK 4 and
   Firefox done (2026-11-24, "Real apps").

## Step 1, 2026-11-14

Venus over vtest, no runtime work but a fix. `gpu/vtest.sh SOCKET` builds
and runs the Mac side; the guest is stock nixpkgs Mesa 26.2.6 for
aarch64-linux (`VN_DEBUG=vtest`, `VTEST_SOCKET_NAME`, its `virtio` ICD).

- **The port** (`gpu/virglrenderer-macos.patch`, on virglrenderer
  `01637fc`): ~40 lines. vtest builds with Venus alone (upstream wants
  vrend); its shm comes from `os_create_anonymous_file` (a POSIX shm
  object, sized at creation: macOS sizes one only once); and an eventfd is
  a FIFO opened read-write and unlinked, one fd that's written, polled and
  passed to the client as an eventfd is (vtest reports no timelines
  without one, and Venus refuses a renderer without timelines). Venus and
  the render server built on macOS as they are.
- **KosmicKrisp**: nixpkgs' macOS Mesa builds it (26.2.6: Vulkan 1.4,
  conformance 1.4.3.2 on the M5 Pro), but without geometry shaders; Mesa
  main (`c9ce420`) has them, built by `gpu/kosmickrisp-main.nix`. Neither
  has `VK_EXT_transform_feedback` (main fills in its properties but
  doesn't advertise it).
- **The runtime**: a Unix socket path the guest gives can grow past
  macOS's 104 bytes on its way to the host's (Linux allows 108). Such a
  path now goes through a short alias of its directory, a symlink in
  `/tmp/macwl-UID/s/` (macOS has no public `bindat`/`connectat`), and
  reads back as the guest's (test `a_unix_socket_path_longer_than_macos_allows`).
- **Vulkan**: `vulkaninfo` in the guest sees "Virtio-GPU Venus (Apple M5
  Pro)", Vulkan 1.4; Venus passes on all KosmicKrisp's device extensions
  but the host-memory, Metal and fd ones it handles itself. `vkcube`
  draws right in the headless compositor (through the software WSI path:
  a copy into `wl_shm`, as expected without the dma-buf extensions).
- **dEQP-VK** (vulkan-cts 1.4.6.1, 3882 cases: smoke, info, memory
  allocation, compute, basic synchronization, simple and instanced draws,
  a slice of the monolithic pipeline tests): 1899 pass, 1 fails, 1982
  not supported. The failure is `info.device_memory_properties`:
  virglrenderer's memory-type spoof puts its host-visible type, which
  isn't DEVICE_LOCAL, in the DEVICE_LOCAL heap; it wants a heap of its
  own (a fix for virglrenderer). Not supported: D24S8 (no such format on
  Apple GPUs; 1044), `vertexInputDynamicState` (440), DRM format
  modifiers (184, the WSI gap), and extensions KosmicKrisp lacks.
- **GL**: Zink loads on Venus and says **GL 2.1 and GLES 2.0**: GL 3.0 and
  GLES 3.0 need transform feedback (`max_stream_output_buffers`,
  `zink_screen.c`), and KosmicKrisp has none. Its GLSL level is 460, and
  with `MESA_GL_VERSION_OVERRIDE=4.6 MESA_GLES_VERSION_OVERRIDE=3.2` it
  says GL 4.6 core and GLES 3.2; `es2gears_wayland` draws right through
  Zink on the compositor. Custom border colours need
  `MESA_KK_EXPERIMENTAL=custom_border`.
- **Not measured yet**: the frame rate. In the headless compositor every
  frame waited ~213 ms for its frame callback: the test compositor (a
  debug build writing each frame as a 7 MB PPM) set the pace, not the GPU
  path. Step 3 measures it.

So against step 1's criteria: Vulkan 1.4 (pass); the dEQP-VK subset 99.9%
of what runs (pass); Zink GL 3.3 core and GLES 3.0 (fail without an
override: transform feedback); a GLES client's pixels (pass); an image
bound to type 1 (not reached by these cases).

**Transform feedback is the gap that matters.** Firefox (WebRender: GL 3.1
or GLES 3.0), GTK 4 (GL 3.2 or GLES 3.0) and Ogre2 (GL 3.3) need the
version but don't use transform feedback, so the override gets them
going; a real fix is `VK_EXT_transform_feedback` in KosmicKrisp, which
already runs geometry shaders as compute (Honeykrisp, Asahi's Vulkan
driver whose geometry code KosmicKrisp shares, does transform feedback
the same way). Upstream work, and the next thing worth doing for GL.

## Step 2, 2026-11-14

The render node, in `linux-abi` (`crates/linux-abi/src/drm/`). `gpu/run.sh
PROGRAM` runs a Linux program with it (`gpu/build.sh` builds the Mac
side and prints the environment macwl-run needs: `MACWL_GPU`, the
directory with `libvirglrenderer.1.dylib` and `virgl_render_server`;
`VK_ICD_FILENAMES` for KosmicKrisp; `MACWL_GPU_DYLD_LIBRARY_PATH`, the
Vulkan loader, since dyld drops `DYLD_*` from an entitled process).
Fable (a second model) checked the uapi against Mesa and libdrm first;
the checklist held.

- **Finding it** (`drm/vfs.rs`): `/dev/dri/renderD128` (a character
  device, 226:128) and the sysfs libdrm's `drmGetDevices2` reads, as a
  virtio-gpu on PCI (1af4:1050): `/sys/dev/char/226:128/device/{drm,
  subsystem -> .../bus/pci, uevent (PCI_SLOT_NAME), vendor, device, ...}`,
  links followed inside the tree. While the GPU is on, `/sys` is this tree
  (a new resolver target, `Target::Dev`, beside `/proc`'s).
- **The node** (`drm/node.rs`, `drm/virgl.rs`): `VERSION` (virtio_gpu),
  `GET_CAP`, `GETPARAM` (blobs, host-visible, context init, alignment
  16 KiB), `GET_CAPS`, `CONTEXT_INIT`, `RESOURCE_CREATE_BLOB` (its inline
  command first), `RESOURCE_INFO`, `MAP`, `EXECBUFFER`, `GEM_CLOSE`, PRIME
  both ways. virglrenderer is `dlopen`ed once per host, in proxy mode: its
  render server is `posix_spawn`ed by `get_server_fd` (never a fork), and
  spawns a worker per context. Every call into it holds one lock; fences
  come back on its sync threads. A blob is the shm fd virglrenderer
  exports; `mmap` of the node at `MAP`'s offset maps that fd as a shared
  window.
- **Sync** (`drm/sync.rs`): fences, timeline syncobjs (create, destroy,
  wait, timeline wait with WAIT_FOR_SUBMIT, query, signal, transfer,
  reset, fds both ways), sync files (a socket pair's near end, readable
  once the fence signals; MERGE, FILE_INFO), and the dma-buf sync ioctls
  on blob fds. Waits block as the runtime's other waits do (parked, made
  again). Found by the CTS: a syncobj's absolute timeout is the guest's
  CLOCK_MONOTONIC, the host's UPTIME_RAW (the host's MONOTONIC runs ahead,
  and every wait timed out at once); and a reset drops a timeline's every
  point (Venus resubmits point 1).
- **Results**: `vulkaninfo` (Venus: "using DRM device
  /dev/dri/renderD128"); `vkcube` draws right in the headless compositor;
  the dEQP-VK subset of step 1 as there (1899 pass, the one failure
  virglrenderer's memory heaps), all 21 basic synchronization cases that
  run pass. Test `venus_through_the_render_node`.
- **Fence round trips** (`gpu/fencebench.c`: submit a command buffer with
  a fence and wait for it; the same source natively on KosmicKrisp):

  | p50 (p90) | KosmicKrisp natively | through the node |
  |---|---|---|
  | empty command buffer | 27–30 µs (36–50) | 68–97 µs (93–161) |
  | 64 MiB fill | 455–465 µs (585–663) | 496–522 µs (659–872) |

  So ~40–70 µs a synchronous round trip on top of native: more than this
  doc's estimate for the wake alone (15–25 µs), under a tenth of a
  millisecond a frame. The hops: the guest's ioctl, the proxy's socket to
  the worker, the worker's ring and queue threads, its retire through the
  FIFO "eventfd" to the proxy's sync thread, the callback, the guest
  task's wake. Not yet broken down: step 3.
- **A worker's death** (2026-11-14; Metal aborts a process on misuse,
  the reason contexts are processes of their own): the guest is told at
  once. virglrenderer's proxy retired a dead context's fences as
  *signalled* (after 100 stalled wakeups), and its sync thread then spun on
  the hung-up socket; and on macOS it never woke at all, `poll` with no
  events asked for not reporting a stream socket's peer going. Our
  virglrenderer patch (`gpu/virglrenderer-macos.patch`) watches the socket
  with a kqueue (EVFILT_READ with a low-water mark no reply reaches: only
  its end fires), stops watching once it's gone, and says the context is
  lost before retiring its fences: a fence id of `UINT64_MAX` on the fence
  callback. The runtime then fails the context's fences (the guest's waits
  get ENODEV: `VK_ERROR_DEVICE_LOST`) and its submissions. Test
  `a_gpu_workers_death_is_a_lost_device`: the worker killed under
  `fencebench`, which gets -4 within a second. A guest waiting on Venus's
  *ring* when it happens (shared memory, polled in the guest) isn't
  reached by any of this: Venus's own watchdog aborts it, after ~14 s, as
  it would on Linux.
- **Not checked yet**: EGL on Wayland and GBM through the node (Zink on
  the surfaceless platform works: GL 3.3, below).

## Step 3, 2026-11-14: overhead

Two benchmarks, each the same source built for Linux (under macwl-run,
through the render node) and natively for macOS (KosmicKrisp directly):
`gpu/fencebench.c` (a submission and a wait for its fence, over and over)
and `gpu/drawbench.c` (offscreen 1920x1080, three frames in flight,
command buffers recorded anew each frame: DRAWS tiny triangles with
their push constants, or PASSES full-screen ones of a heavy fragment
shader). `gpu/build.sh` builds them (glibc ones for Linux from nixpkgs'
cache, so no Linux builder; SPIR-V with glslang).

**Throughput** (fps, two runs each): the pass criteria hold.

| | natively | through the node | |
|---|---|---|---|
| 10,000 draws a frame | 180–189 | 171 | 91–95% (criterion 85%) |
| 1,000 draws a frame | 4380–4512 | 3538–3563 | 79–81% |
| 16 full-screen passes | 1653–1694 | 1565–1696 | 95–100% (criterion 95%) |

What the small frames pay is a fixed ~50 µs a frame: the round trip
below, 0.05 ms of a 120 Hz frame's 8.3.

**A fence's round trip** (fencebench, empty command buffer, p50): 25–27 µs
natively, 64–81 µs through the node. `MACWL_GPU_TRACE=1` (macwl-run's
environment; `=2` also logs execbuffers) stamps each fence through its
execbuffer, virglrenderer's callback and the guest's wait, and prints the
segments as the context goes (`drm/trace.rs`):

| p50 | |
|---|---|
| execbuffer, before virglrenderer | 1.7 µs (5.2 before reading the struct in one read: each read of guest memory walks its page tables) |
| `virgl_renderer_submit_cmd` | 2.8 µs (a one-way socket send) |
| making the fence (`context_create_fence`) | 4.4 µs (another) |
| fence made → signalled (worker, GPU, proxy) | 33–41 µs (the native round trip is ~27: ~6–14 µs in vkr's ring and sync threads, the FIFO "eventfd" and the proxy's sync thread) |
| signalled → the guest's wait returns | 9–10 µs (the runtime's wake, as for any wait) |
| the rest, in the guest | ~10 µs: Venus encodes `vkQueueSubmit` on its ring, then makes *two* execbuffers a submission (`vkSubmitVirtqueueSeqnoMESA` on ring 0, `vkWaitRingSeqnoMESA` on the queue's ring 1 with the fence), the syncobj reset |

Nothing left is one big cost. What would cut it: the eventfd as a kqueue
user event rather than a FIFO (the proxy and worker are ours to patch),
the two execbuffers' sends as one (they're consecutive), a short spin
before a fence wait sleeps (trading a CPU for ~5 µs; not by default).
Not done: none is worth it until presenting (step 4) says the frame's
budget needs it.

## Step 4, 2026-11-14: presenting

**Zero copy.** The guest's Wayland WSI is on its *prime* path: it renders
to an optimal image, then copies it on the GPU into a linear buffer
exported as a dma-buf, which it presents with `zwp_linux_dmabuf_v1`. Here
that buffer is a GPU blob, shared memory, which the shell maps and draws
from as it does a `wl_shm` pool (`Host::frame_dmabuf`); other hosts get a
copy. (Rendering to linear *images* on host memory, the other way,
KosmicKrisp couldn't do then: it took them only as textures. Our patch
allows it since 2026-11-24, "Real apps".) Fable traced what selects the path in Mesa's WSI and
what virglrenderer needed:

- virglrenderer (`gpu/virglrenderer-macos.patch`): advertises
  `VK_EXT_external_memory_dma_buf` (not image modifiers: with modifiers
  hidden, WSI takes the prime path whatever device the compositor names),
  takes it and `VK_KHR_external_memory_fd` out of the driver's device
  extensions again, allocates any memory the guest may export as host shm
  imported as host memory (whatever its type: WSI's sync-file probe uses
  the device-local one), and makes dma-buf buffers host-allocation ones.
- The compositor: `zwp_linux_dmabuf_v1` v4+ with default feedback naming
  the guests' render node (226:128; the vendored Smithay now sends a
  dev_t as Linux's 8 bytes), XRGB/ARGB8888 with LINEAR and INVALID (what
  prime buffers carry) modifiers, one plane. WSI's stride is 256-byte
  aligned, offset 0: what the shell's linear textures need.
- The runtime, found on the way: a sync file holds its fence (Venus resets
  the syncobj right after exporting one); a timeline's point 0 is its last
  fence (Venus exports point 0; without this the export failed and WSI
  committed frames the GPU hadn't finished: black frames in the dumps); an
  empty execbuffer is a fence alone; `fstat` of the node is the node
  (libdrm finds the device by its number; Zink on EGL Wayland failed).
- Zink presents the same way (kopper on Venus's WSI): `es2gears_wayland`
  right in the dumps.
- Test `a_gpu_client_presents_finished_frames_as_dma_bufs`:
  `gpu/keyframe.c` (a Vulkan client that draws a new colour for each key)
  under the headless compositor, typed at; each frame's colour right, each
  buffer a blob.

**Latency** (`gpu/latency.sh`: keyframe in macwl-shell, the shell typing
40 keys and timing each to its answer's `presentedTime`; 120 Hz). Today
the machine ran slower than the Done table's day (native 10–11 ms p50
against 6.2 then), so these compare with each other:

| p50 / p90, ms | |
|---|---|
| native Metal (`native-probe metal --no-capture 30`, 4 runs) | 10.0–11.2 / 15.7–16.7 |
| the shell's own (`macwl-shell --latency --auto 30`) | 11.3 / 17.0 |
| keyframe through the node, FIFO (3 runs) | 12.5–12.8 / 18.1–19.0 |
| keyframe, mailbox (2 runs) | 13.6–14.6 / 18.4–19.4 |
| keyframe, the shell copying (`MACWL_SHM_COPY=1`) | 16.0 / 21.2 |

So a guest GPU client is ~1.5–2 ms behind native at p50 and ~2 ms at p90:
just outside step 4's target (1 and 2 ms). The gap is the client's own
key → commit, 1–2.5 ms, where a native app presents from inside its
command buffer: the key's way to the guest, Venus's present thread, the
blit, the fence wait, the commit. Zero copy is worth ~3.3 ms over copying.
Mailbox is no faster. What would close it: see where key → commit goes
(`MACWL_GPU_TRACE` covers the GPU part); the blit could go if the shell
sampled the optimal image itself (an IOSurface, a Mach-port channel); and
the composite pass could go for a full-screen client (its buffer as the
layer's contents).

### Under 1 ms? (2026-11-14, continued)

Traced on one clock (the host's uptime: `MACWL_KEY_TRACE=1` in the shell
and compositor, `KEYFRAME_TRACE=1` in keyframe, `NATIVE_TRACE=1` in
native-probe, the system call log), on the direct full-screen path:

- **The GPU wakes slowly.** After ~150 ms idle, even native KosmicKrisp
  takes ~1.4 ms for a frame's clear and copy (0.2 warm); the GPU's own
  timestamps say the work is short, so it's the wake. The shell now
  starts a tiny GPU job the moment it sends a key (on by default,
  `MACWL_GPU_PREWARM=0` off): key → commit 2.4 → 1.7 ms. Keeping it warm
  while typing (`MACWL_GPU_KEEPWARM_MS`) gains ~0.15 ms more, not by
  default; bigger warm-up jobs don't help.
- **The compositor held keys** for the rest of its loop's turn (~180 µs)
  before flushing them: it flushes at once now.
- **The shell's frames went through compositing**: its compositor mode
  blitted the window into the drawable, so the drawable couldn't be
  framebuffer-only. GPU done → glass was ~9.3 ms against native's 6.3; the
  window is now drawn by the same quad pass as popups, the drawable is
  framebuffer-only, and it's 6.4. (This is every client's latency, not
  only GPU ones'.)
- What's left, on the direct path (under CPU load from other work): native
  key → glass p50 7.2 ms, keyframe 9.5 (key → commit 2.0 loaded, 1.7 idle;
  the shell's composite 0.5 ms; then as native). Native's own render is
  ~1 ms of its total. So ~1.2–1.5 ms over native, not yet under 1.
- **Measured again** (later the same day, another workload keeping the
  GPU ~37% busy, so neither side woke a cold GPU; samples on the direct
  path only): native Metal key → glass p50 6.96 / p90 10.73 ms (43
  samples), keyframe through the node 7.61 / 9.96 ms (99 of 200); its key →
  commit 1.09 ms. **0.65 ms over native at p50**, under step 4's 1 ms; to
  confirm on an idle machine, where the GPU's wake is back (the warm-up
  covers most of it). The shell now draws its background and surfaces in
  one pass (no separate clear pass; the composite's 0.5 ms is reading the
  client's frame, not the clear).
- **On an idle machine** (2026-11-18; plugged in, nothing heavy running):
  three alternating pairs of 200 keys, native `native-probe metal
  --no-capture 200` against `gpu/latency.sh 200`. Native p50 6.97, 5.92,
  6.53 ms; keyframe 7.23, 7.61, 7.82; its key → commit 0.98–1.08. Means:
  p50 6.47 against 7.55, **~1.1 ms over native**; p90 9.84 against 10.26
  (+0.4); min 2.69 against 3.57 (+0.9, the steadiest: a key's phase in
  the 8.3 ms frame moves p50 by ±0.5 ms between runs of the same thing).
  So the warm 0.65 doesn't hold once the GPU sleeps between keys: ~0.9–1.1
  ms over native, at the target rather than under it. (A fourth native run,
  p50 20.75 and min 16.6, went through compositing and is left out.) Key
  → commit is most of the difference; the warm-up covers part of the
  GPU's wake, not all.
- Where a blocked guest thread's wake goes after ~150 ms idle
  (`MACWL_WAKE_TRACE=1` times guest runs): 81 µs from a message to the
  guest's next clock reading, native 35; ~10 of it is waiting in `poll`
  rather than `read` (native measures the same difference), ~11 entering
  the guest after the host thread slept, ~20 the dispatcher. Small next to
  the GPU's wake, which a key's answer waits on anyway.
- An IOSurface shown as the layer's contents (no composite) was looked at
  with Fable: feasible with public APIs (an IOSurface's Mach port handed
  over a bootstrap name from the worker to the shell; KosmicKrisp writing
  it through a no-copy buffer over its memory), but it saves at most the
  0.5 ms composite, may cost a frame in Core Animation's transaction, and
  can't be timed with `presentedTime`. Not built.
  Tried natively on 2026-11-18 (see "IOSurface direct display" below):
  it does cost the frame.
- Left to try: the runtime's wake of a blocked guest thread (102–132 µs
  against native's 45 after idle), Venus's per-frame CPU work (~0.35 ms),
  the prime path's blit (rendering straight to linear memory).

### Implicit fencing, 2026-11-18

Where the idle machine's ~1 ms over native went, traced (`MACWL_KEY_TRACE`,
`KEYFRAME_TRACE`, `MACWL_STRACE` on the uptime clock; the shell now also
prints Metal's own scheduled / GPU start / GPU end times):

- The key reaches keyframe ~215 µs after the shell sends it (most of the
  compositor's apparent ~110 µs was the trace's own `eprintln!`s), and
  keyframe's acquire, record, submit and present take ~200 µs.
- Then ~560 µs to the commit: Venus's present thread blocks on the frame's
  sync file (`vn_wsi_sync_wait`, because virtio-gpu has no implicit
  fencing) until the GPU has drawn it and the fence has come back, then
  imports it into the dma-buf and commits.
- The shell's composite: ~0.1 ms encoding, ~0.1 ms to the GPU scheduling
  it, and a steady 0.247 ms on the GPU: a full-screen read of the client's
  linear buffer and write of the drawable (3024×1964, 48 MB, ~190 GB/s:
  bandwidth). Native only clears.

Venus can skip its wait: drirc's `venus_implicit_fencing` (default off)
makes it present without the async present thread, the fence going into
the dma-buf (`IMPORT_SYNC_FILE`) and the commit out at once; the
compositor is then to wait, as a Linux compositor waits on a dma-buf's
fences. Explicit sync (`wp_linux_drm_syncobj_v1`) isn't an alternative:
Venus exports no timeline semaphores, so Mesa's WSI never uses it.

So macwl-run sets `venus_implicit_fencing=true` for guests when the GPU is
on, and tells the compositor of each imported fence over a socket next to
the Wayland one, `$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY.fences`
(`linux-abi` `drm::fences`, `macwl_compositor::fences`): `WAIT seq key`
as the client imports it, before its commit, and `DONE seq` once it has
signalled. A buffer's key is what names its memory in both processes: a
POSIX shm object's name, which macOS keeps after unlinking and reports
through `proc_pidfdinfo(PROC_PIDFDPSHMINFO)` (`fstat` says device 0,
inode 0 for every one), or a file's device and inode. The WAIT is in the
fences socket before the commit is sent, so the compositor reads that
socket before looking (no race between the two). The shell encodes the
composite at once with `encodeWaitForEvent` on an `MTLSharedEvent` it
signals as DONE comes: the GPU starts reading the moment the client's
drawing is done, the encoding and scheduling already behind it. A
connection that ends signals all it was waiting on (no shell hung on a
dead runtime); a lost device fails its fences, which send DONE too. The
compositor's CPU path (a buffer it copies) waits on the CPU. With no
compositor listening, the import waits for the fence itself, as Venus
would have, so turning it on is safe with any compositor.
`DMA_BUF_IOCTL_EXPORT_SYNC_FILE` now gives a buffer's last imported fence.
`MACWL_ENV_venus_implicit_fencing=false` turns it off.

Measured as key → GPU done, which a key's phase in the frame doesn't move
(glass is the next refresh after it: its p50 moves ±0.5 ms between runs
of the same thing), interleaved, two rounds of 150 keys each, idle
machine:

| key → GPU done, p50 | round 1 | round 2 | all | over native |
|---|---|---|---|---|
| native Metal (`NATIVE_TRACE`) | 0.86 | 0.73 | 0.82 ms | |
| keyframe, Venus waiting | 1.88 | 1.94 | 1.90 ms | +1.08 |
| keyframe, implicit fencing | 1.34 | 1.40 | 1.35 ms | **+0.53** |

Key → commit 1.17 / 1.13 → 0.46 / 0.53 ms; key → glass p50 in the same
runs 8.30 / 9.08 → 7.96 / 7.89. **About 0.5 ms over native**, under step
4's 1 ms, with the GPU not kept warm. (Both guest modes had long tails in
these runs, p90 ~5 ms, as the machine's other work had then.) What's left
is mostly the composite's full-screen copy (~0.25 ms GPU) and the
client's ~0.2 ms of Venus CPU work.

### IOSurface direct display, 2026-11-18

The composite left after implicit fencing (~0.25 ms on the GPU, a full-
screen copy at memory bandwidth, plus ~0.2 ms encoding and scheduling)
would go if the client's buffer were an IOSurface the shell's layer showed
as its `contents`. Whether that's as quick to glass as a framebuffer-only
drawable was the question, tried natively before any plumbing
(`native-probe`):

- A layer's `contents` has no `presentedTime`, and ScreenCaptureKit makes
  WindowServer composite, so neither times it. Watching the replaced
  surface go out of use (`IOSurfaceIsInUse`) looked like a signal (for a
  drawable it lagged `presentedTime` by ~0.5 ms once) but wasn't steady:
  a drawable's surface was sometimes released 0.08 ms after the event, and
  the contents path's median moved 5.3 → 8.9 ms between identical runs.
  Nor do a CVDisplayLink's timestamps mark the refreshes (`presentedTime`s
  fall evenly across its period).
- What does tell: a full-screen CAMetalLayer presenting inside a Core
  Animation transaction (`presentsWithTransaction`, the path a `contents`
  change takes, `NATIVE_WITH_TRANSACTION=1`), against presenting as usual,
  two pairs of 100: p50 17.26 / 15.75 ms against 7.42 / 7.30, min 5.28 /
  4.15 against 3.53 / 3.15. **About a frame slower.**

So showing a client's IOSurface through Core Animation would trade the
~0.4 ms composite for a frame (8.3 ms). Not built. Saving the composite
needs the client's frame drawn into the drawable itself: built next.

### Drawing into the drawable, 2026-11-18

The GPU worker copies a full-screen client's frame straight into the
shell's drawable, which the shell then presents as it is.

What had to hold first (`native-probe metal`, in one process):

- A framebuffer-only drawable's IOSurface takes writes through another
  texture made over it (`NATIVE_VIA_SURFACE=1`, red and blue checked by
  eye), and presenting it so is as quick (p50 7.75 / 8.31 against 8.07).
- It isn't linear memory: its format is `&BGA`, Apple's lossless-compressed
  BGRA (`NATIVE_VIA=cpu|buffer` show it), so a copy into a buffer over it
  won't do; a texture over it is needed. A drawable that isn't
  framebuffer-only is plain `BGRA` but composited (p50 19.29 / 17.91
  against 7.85 / 8.70, `NATIVE_FBONLY=0`).
- An unprivileged process can still register a bootstrap name, and an
  IOSurface crosses to another process as a Mach port.

How (on by default; `MACWL_DIRECT=0` is off):

- **KosmicKrisp** (`gpu/kosmickrisp-macwl/`, ours alone, after the
  transform feedback series): `VK_EXT_external_memory_metal`'s
  `MTLTEXTURE` handle type, for a dedicated image only, the image binding
  the texture as its plane's own; made resident (Metal 4 tracks nothing
  by itself: without that, the first copy lost the device).
- **The GPU worker** (`vkr_direct.c` in `gpu/virglrenderer-macos.patch`):
  finds the shell through `$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY.direct` (a
  bootstrap name) and says HELLO with its Mach port. A command buffer
  copying a whole BGRA image into a buffer bound to shared memory is a
  prime blit; when one is submitted for a buffer the shell has offered a
  drawable for (by its shm object's name, as `fences`), the worker first
  submits its own copy, the swapchain image into a VkImage over a texture
  over the drawable's IOSurface (kept per surface: drawables recycle a
  few), taking the blit's waits and signalling a semaphore the blit then
  waits on; it says CLAIM, and DONE when its fence signals. The blit runs
  after as before, so the client's buffer is right for anything that
  composites it later.
- **The shell** (`crates/shell/src/direct.rs`): while one opaque surface
  exactly fills the drawable, holds a drawable (three while it does, two
  otherwise: with three all the time, composited frames reached the glass
  ~3 refreshes later, p50 35.6 against 10.6–13.8 ms) and offers
  its IOSurface for that surface's buffers (REKEY as it learns more);
  presents it on DONE, from the receive thread; for a frame claimed (or
  presented already), keeps the scene's books and draws nothing. When
  that stops being so it revokes; a claim never done is given up on after
  200 ms (a dead worker). With no worker, or a frame not claimed (within
  4 ms or by its fence), it composites as before.
- `gpu/keyframe.c` now draws at the output's scale (`wl_output.scale`,
  `wl_surface.set_buffer_scale`; `KEYFRAME_SCALE=1` the old way), as a
  HiDPI client does: at 1× its 1512×982 buffer was shown centred, never
  filling the drawable (and the composites measured before read 6 MB, not
  24).

Measured as key → frame finished (native: GPU done; composited: the
shell's GPU done; direct: DONE, the drawable presented), interleaved, three
rounds of 150 keys, keyframe full-screen at 2×, idle machine (load ~3–4;
`caffeinate -d`, the display having gone to sleep on a first try):

| p50, ms | round 1 | round 2 | round 3 | over native |
|---|---|---|---|---|
| native Metal | 0.93 | 1.01 | 1.54 | |
| composited (`MACWL_DIRECT=0`) | 1.93 | 2.36 | 2.48 | +1.00 / +1.35 / +0.94 |
| direct | 1.30 | 1.70 | 1.72 | **+0.37 / +0.69 / +0.18** |

About 0.4 ms over native, from ~1.1 for a full-screen client composited
(its 24 MB composite and blit). Key → glass p50 in the same runs, direct
against composited: 11.41 / 12.11 / 12.07 against 13.26 / 12.48 / 12.95
(native's 10.92 / 9.56 / 11.26 were high throughout: composited by
WindowServer, it seems, after the display woke).

The Mac was on battery for all of this (Low Power Mode: everything
slower; key → commit 0.7–0.9 ms where it had been ~0.5), so these are
comparisons more than figures. Again later, the drawable count switching
as above, two rounds of 80: key → glass p50 direct 12.17 / 12.51, with
three drawables fixed 11.78 / 12.86, composited 14.50 / 13.45, native
11.31; at 1× (never direct) direct on and off alike (11.33 / 13.02).

Again on 2026-11-24, without Low Power Mode (on battery, `powermode 0`;
load ~2–3), the same three interleaved rounds of 150:

| p50, ms | round 1 | round 2 | round 3 | all | over native |
|---|---|---|---|---|---|
| native Metal | 1.59 | 1.38 | 1.41 | 1.50 | |
| composited (`MACWL_DIRECT=0`) | 2.98 | 2.95 | 2.95 | 2.96 | +1.46 |
| direct | 1.90 | 1.90 | 1.91 | 1.90 | **+0.40** |

The guest numbers were steady from round to round: p90 3.24 composited
and 2.15 direct. The composite was longer than the week before: about
0.9 ms from encoded to scheduled, and 0.6–0.75 ms on the GPU. So was
native, 1.5 ms where it had been 0.8–1.0. Key → glass p50 was 8.45 /
8.45 / 8.81 direct, against 9.22 / 9.46 / 9.60 composited. Native glass
was 7.78, then 11.18 / 11.34; the last two look like WindowServer
compositing it, as before. Key → commit was 0.92 in every guest run.
**Direct stays ~0.4 ms over native; composited is ~1.5 ms over.**

## Real apps, 2026-11-24

GTK 4 and Firefox draw on the GPU, in the headless compositor and in
macwl-shell, each confirmed by its own renderer report. Nothing in Venus,
Zink or virglrenderer needed changing; the runtime did:

- **Mesa picked llvmpipe for GL.** Its loader maps the `virtio_gpu`
  kernel driver to the virgl Gallium driver, which finds no virgl context
  on our node (Venus only: "No virgl contexts available on host") and
  falls back to software without a word, for EGL, GLX and GBM alike.
  `MESA_LOADER_DRIVER_OVERRIDE=zink` picks Zink; macwl-run now sets it
  for guests when the GPU is on (`MACWL_ENV_MESA_LOADER_DRIVER_OVERRIDE`
  overrides). GTK 4 got by without it (it refuses GL on llvmpipe, "Not
  using GL: renderer is llvmpipe", and takes Vulkan); Firefox doesn't.
- **`mincore`**, unimplemented, is how libglvnd and Mesa tell what
  `eglGetDisplay` was given (`_eglPointerIsDereferenceable`: can the
  pointer be read, so is it a `wl_display`?). ENOSYS meant no: the wrong
  platform, and Firefox's probe reported "libEGL no display". Now every
  mapped page is resident, a hole is ENOMEM (`linux-abi` `syscall/mem.rs`;
  `guest/mm.c`).
- **`/sys/bus/pci/devices`**: libpci (Firefox's probe asks it for the
  GPU's PCI ids) exits on "Cannot open /sys/bus/pci/devices". The node's
  sysfs (`drm/vfs.rs`) now lists the GPU there (`0000:00:02.0`, a link to
  its device directory, with the `irq` and `resource` files libpci reads).
- `gpu/run.sh` now gives the guest nixpkgs Mesa's EGL vendor file
  (`__EGL_VENDOR_LIBRARY_FILENAMES`, for libglvnd) and GBM backends
  (`GBM_BACKENDS_PATH`), which NixOS keeps in `/run/opengl-driver`.

**GTK 4** (nixpkgs' 4.24 `gtk4-widget-factory`, under bash: it's a
wrapper script; the session's env: icon themes, the SVG pixbuf loader,
GStreamer's plugins): with `GSK_DEBUG=renderer`, `GSK_RENDERER=gl` says
"Using renderer 'GskGLRenderer'" (GLES 3.1 through EGL on Wayland, Zink
on Venus: `eglinfo -B -p wayland` names `zink Vulkan 1.4(Virtio-GPU Venus
(Apple M5 Pro) (MESA_KOSMICKRISP))`), `GSK_RENDERER=vulkan` "Using renderer
'GskVulkanRenderer'" (Venus is the guest's only Vulkan device), and
without `GSK_RENDERER` it takes GL. (`ngl` is now `gl`.) Each frame is a
GPU blob shared with the compositor (a dma-buf: whole 16 KiB pages), and
the window draws right in both (checked by eye in macwl-shell, and in the
headless dumps). GDK's Vulkan "dmabuf" feature (importing dma-bufs) is off:
it wants `VK_EXT_image_drm_format_modifier`, which virglrenderer hides
(step 4). Test `gtk4_draws_with_gl_and_vulkan`.

**Firefox** (nixpkgs' 160, `firefox-unwrapped`, sandboxes off with the
`MOZ_DISABLE_*_SANDBOX` variables as before; in its profile
`gfx.webrender.software=false`, and hardware WebRender forced with
`gfx.webrender.all` and `layers.acceleration.force-enabled`, though its
decision log says both were "available" by default anyway: untried
without). The unwrapped binary `dlopen`s `libEGL.so.1`, `libgbm.so.1`
and `libpci.so.3` by name, which nixpkgs' wrapper puts on its
`LD_LIBRARY_PATH`: libglvnd, libgbm (a package of its own) and pciutils
here. Its GPU probe (`gfxtest glx -w`, a child process that decides
whether WebRender may use the GPU) then says vendor 1af4, device 1050,
`DRI_DRIVER zink`, renderer Zink on Venus, render device
`/dev/dri/renderD128` (test `firefoxs_gpu_probe_finds_zink_on_venus`), and
`about:support` (dumped with Marionette, `--marionette` and
`MOZ_REMOTE_ALLOW_SYSTEM_ACCESS=1`, in macwl-shell):

| | |
|---|---|
| Compositing | WebRender (not "WebRender (Software)") |
| GPU #1 | zink Vulkan 1.4(Virtio-GPU Venus (Apple M5 Pro) (MESA_KOSMICKRISP)), 0x1af4 / 0x1050, mesa/zink 26.3.0 |
| WebGL 1 and 2 Driver Renderer | Mesa -- zink Vulkan 1.4(Virtio-GPU Venus ...), OpenGL ES 3.1 |
| Window Protocol | wayland |
| WEBRENDER_COMPOSITOR | blocklisted by Firefox itself (FEATURE_FAILURE_WEBRENDER_COMPOSITOR_DISABLED) |
| DMABUF | available (with libgbm; without it FEATURE_FAILURE_NO_LIBGBM), and used: WebGL frames are GBM dma-bufs |

A test page (gradients, rounded translucent boxes with shadows, a spinning
conic gradient, a WebGL 2 canvas) draws right; its window's frames are
GPU blobs.

**Dma-bufs from GBM.** Firefox shares WebGL and canvas frames as
dma-bufs it allocates with GBM (`DMABufSurfaceRGBA::CreateGBM`), and at
first every GBM allocation failed on our node, so Firefox logged
"SurfaceFactory_DMABUF::Create() failed, fallback to SW buffers" and
copied frames through shared memory. Five things stood in the way, found
one after the other with a small GBM program, Mesa's source and the
LunarG `api_dump` layer in the guest:

1. **Zink offers dma-bufs only with `VK_EXT_queue_family_foreign`**
   (with `external_memory_fd` and `external_memory_dma_buf`:
   `caps.dmabuf`, `zink_screen.c`); without it GBM falls back on dumb
   buffers, which a render node has none of. KosmicKrisp lacks it, so
   Venus didn't pass it on. virglrenderer now offers it (and takes it out
   of the device it makes): KosmicKrisp has one GPU and ignores queue
   family indices in barriers, so an ownership transfer is a plain
   barrier.
2. **A dma-buf image is a linear image in host memory**, which
   KosmicKrisp can make (a linear `MTLTexture` over the memory's
   `MTLBuffer`; step 4's "linear images on host memory" was wrong: optimal
   ones are what it can't) but wouldn't let be a **color attachment**, as
   input attachments are made 2D arrays and Metal has no linear arrays.
   Our KosmicKrisp patch (`gpu/kosmickrisp-macwl/0002`) allows linear
   color attachments; a linear image keeps a plain 2D texture and has no
   input attachment view (read as one, it's a null image). Zink asks for
   input attachment usage on images it imports.
3. **virglrenderer translates the handle type**: an image format query or
   `vkCreateImage` with a dma-buf (or opaque fd) handle type asks the
   driver about a host allocation instead, and the guest is told it can
   export and import it (its fd the blob's), as buffers already were.
4. **Imports of shm blobs**: Venus imports a dma-buf by its resource id,
   and virglrenderer could import only dma-buf and opaque fds. An shm
   resource (a blob of this context or, by PRIME, another's) is now
   imported as host memory too, through a mapping of its own of the same
   pages (`mach_vm_remap`), so it outlives the resource if the guest
   closes that before its `vkFreeMemory` reaches the worker. (A resource
   made from exportable memory held an fd where every other shm resource
   holds its mapping; it's mapped now too.)
5. **PRIME on an fd with no context**: Zink turns each dma-buf it exports
   into a GEM handle on the GBM device's fd, which never has a Venus
   context; the node kept handles only in the context and said EINVAL.
   An fd now has handles of its own until it makes a context, which takes
   them (`drm/node.rs`, `drm/virgl.rs`).

And one in the compositor: it offered XRGB/ARGB with the LINEAR modifier
as well as INVALID. Firefox asks GBM for the compositor's modifiers
first; without `VK_EXT_image_drm_format_modifier` Zink ignores an
explicit LINEAR and makes an optimal image it can't export, and Firefox
gave up (it falls back only if the allocation itself fails). The
compositor now offers INVALID alone (the implicit layout, which here is
always linear), so Mesa refuses the modifier allocation and Firefox takes
its fallback, `GBM_BO_USE_RENDERING | GBM_BO_USE_LINEAR`, which works.
Mesa's prime buffers say INVALID, so presenting is as before. (Offering
`VK_EXT_image_drm_format_modifier` instead would also work for Firefox
but moves the guest WSI from its prime blit to rendering into linear
images, which the drawable path, "Drawing into the drawable", hooks
into; not done.)

Now Firefox's WebGL frames are dma-bufs: `CreateGBM`, `Serialize`,
`ImportSurfaceDescriptor` and `CreateTexture` in its `Dmabuf` log, no
fallback, the test page's WebGL 2 triangle right. Firefox 160 without a
GPU process runs WebGL in the main process (remote canvas), so these
cross between two of its GL contexts, not processes; between processes
is test `gbm_dma_bufs_between_processes` (`gpu/gbmshare.c`: a linear
buffer written in one process, imported and read in another). GBM
allocations without `GBM_BO_USE_LINEAR` still make images that can't be
exported (Zink needs modifiers for that), and dumb buffers
(`GBM_BO_USE_WRITE`) fail as on any render node.

Two more, found with Steam's web helper on Zink (docs/steam.md, "Steam's
UI on the GPU"), where Mesa's GLX on DRI3 shares Xwayland's buffers:

- **A render node sent over a socket** (DRI3Open's answer) arrived as
  `/dev/null`, the host fd a render node's entry stands on; its state is
  the entry's kind, which a host fd can't carry. It goes as a marker now,
  a socket with an `SO_SNDLOWAT` Linux programs can't set, and arrives as
  the same node (the same open file, as on Linux), held until received by
  the message's receipt (`syscall/net.rs`, `render_nodes`).
- **PRIME imports found the wrong blob**: by the fd's device and inode,
  which macOS gives as 0 for every POSIX shm object, so each import was
  the blob exported last. Now by the shm object's name, as the compositor
  and virglrenderer already know buffers (`drm/fences.rs`, `buffer_key`).

`gpu/gbmshare.c` now sends two buffers and a render node: the child
makes its GBM device on the node it receives and reads each buffer's own
pattern.

Found on the way, not about the GPU:

- **`about:support` never loaded** with audio on: its media section asks
  for the audio backend (`windowUtils.currentAudioBackend`), which starts
  cubeb through Firefox's audio IPC server, an event loop on mio. mio's
  waker is an eventfd it never reads, watched edge-triggered: each wake is
  a write, and Linux wakes epoll at every write. Ours, a kqueue that only
  says "ready", gave an edge-triggered watcher the first write and none
  after, so the server slept through the main thread's second request and
  the main thread waited for ever. Now an eventfd write takes the event
  out of its kqueue and triggers it again, a new edge each time
  (`syscall/kfd.rs`; test `eventfd_and_timerfd`). Found with
  `MACWL_STRACE`, which now logs a call that may block as it's made too
  (`... `), not only as it returns: a call that never returns was
  invisible.
- **`HV_EXIT_REASON_UNKNOWN`** (exit reason 3, "unexpected VM exit"):
  Firefox's main process died of it in 6 of the session's first 7 runs
  (with the GPU or not; then none in 4 under `MACWL_STRACE`)
  (the ROADMAP's "reason 3", item 12), at ordinary instructions in libxul
  (a load, a store pair, an `adrp`) at a different place each time, most
  right after a page fault there had been handled (`ESR_EL1` an
  instruction or data abort at that pc, `ELR_EL1` the pc). Then three more
  in child processes over the next few runs, and none in 11 after that,
  as if it happens only while a mapped file's pages are cold on the host
  (unconfirmed: making them cold needs root). Running the vCPU again
  carried on correctly every time, so macwl-run now does that, up to 16
  times in a row at one pc before giving up with the full report (the
  pc's file and offset, its instruction); `MACWL_UNKNOWN_TRACE=1` logs
  each one.

## Polygon modes in KosmicKrisp, 2026-11-25

DXVK requires `fillModeNonSolid` (D3D11's wireframe fill mode) and skips a
device without it, which KosmicKrisp didn't offer: Deadlock (docs/steam.md)
fell back to llvmpipe. `gpu/kosmickrisp-macwl/0003` offers it and sets the
render encoder's `triangleFillMode` as `polygonMode` changes:
`VK_POLYGON_MODE_LINE` is `MTLTriangleFillModeLines`; Metal has no points
mode, so `VK_POLYGON_MODE_POINT` draws edges too.

## DRM format modifiers, 2026-11-25

Xwayland with glamor (on Zink on Venus) is what gives an X11 Vulkan client
DRI3, so a GPU present path: without it Mesa's X11 WSI copies each frame
through the X socket (`PutImage`). Glamor's window pixmaps are plain GL
textures that Zink makes shareable only when they're exported, and it does
that only through `VK_EXT_image_drm_format_modifier` ("Error getting
buffer" in Xwayland's log, and no Wayland buffer for its window), which
KosmicKrisp lacks. virglrenderer now offers it with one modifier,
`DRM_FORMAT_MOD_LINEAR`, a linear image (in `gpu/virglrenderer-macos.patch`,
`emulate_drm_format_modifier`):

- format queries (`vkGetPhysicalDeviceFormatProperties2`) list the linear
  modifier with the format's linear tiling features. The modifier lists
  are taken out of the chain for the driver and put back **where they
  were**: the reply's chain is encoded in order, and the guest's decoder
  (`vn_decode_VkFormatProperties2_pnext`) faulted on them moved;
- image format queries and `vkCreateImage` with
  `VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT` become linear tiling (a
  modifier list without the linear one, or another explicit one, is
  refused); `vkGetImageDrmFormatModifierPropertiesEXT` says linear; a
  memory plane's subresource layout is the color aspect's;
- an explicit layout (an imported dma-buf's) stays in the chain with the
  linear image, and KosmicKrisp lays its rows out as far apart as it says
  (`gpu/kosmickrisp-macwl/0005`), if Metal can have that; otherwise
  KosmicKrisp's own, shortest pitch. Without it, a window whose client
  aligned its rows to 256 bytes, farther apart than KosmicKrisp's own
  (vkcube 480 or 479 pixels wide; Steam's updater), was read through
  Xwayland with KosmicKrisp's shorter pitch, the picture sheared; at 448 or
  1920 pixels wide the two pitches agree;
- the extension is taken out of the device the driver makes.

`VKR_NO_DRM_MODIFIER=1` in the render server's environment turns it off.
Wayland presents are unchanged (the compositor offers only the implicit
modifier, so the guest WSI keeps its prime blit: vkcube 111 fps either
way). Through Xwayland with glamor, vkcube over X11 runs at 113 fps (67
through the software path, 5 before Unix sockets had Linux's buffers).
Test `drm_format_modifiers_are_linear` (`gpu/modifiers.c`).

## Transform feedback in KosmicKrisp, 2026-11-14

`gpu/kosmickrisp-transform-feedback/` (ours, ten commits on Mesa
`c9ce420` meant for upstream, applied by `gpu/kosmickrisp-main.nix`;
written by a subagent in its own Mesa checkout, then revised for review:
the passthrough GS built on first capture, a NIR io option in place of an
output-trimming workaround, no compute path while capture is off): `VK_EXT_transform_feedback`, captured the way Honeykrisp
does on top of the shared geometry shader emulation (`src/poly`): the GS
rasterization vertex function writes the captured outputs, after the GS
count pass, its prefix sum and the pre-GS program have placed each
primitive and advanced the buffer offsets and stream queries. A pipeline
capturing from its VS or TES gets a passthrough GS. Counters, stream
queries, `vkCmdDrawIndirectByteCountEXT` and `geometryStreams` work;
`transformFeedbackStreamsLinesTriangles` doesn't, nor do primitive counts
for draws that don't capture.

- dEQP-VK `transform_feedback.simple.*` and `primitive_restart`: 4983
  pass, 0 fail (2912 not supported: mostly more than 4 streams);
  `fuzz.*`: 830 pass, 0 fail; a smoke set (geometry, draws, clipping,
  tessellation, queries): as without the patch.
- **Zink now says GL 3.3 core and GLES 3.1 without an override**,
  through the render node (was 2.1 and 2.0): enough for GTK 4, WebRender
  and Ogre2. What holds it below GL 4.0 and GLES 3.2 now is
  `ARB_texture_buffer_object_rgb32`: RGB32 texel buffers, which
  KosmicKrisp enables only on Apple GPU family 11 (`kk_format.c`); the M5
  Pro is family 10.
- Upstreamable with work: a reviewer would likely want the passthrough GS
  made at draw time (as Honeykrisp does) rather than at pipeline creation,
  the output trimming (a Metal linking gap) fixed in `nir_opt_varyings`,
  and primitive counting for draws that don't capture. Any capturing
  pipeline takes the compute VS + GS path, even with capture off.

## Deadlock's main menu on the GPU, 2026-11-27

Deadlock's main menu (docs/steam.md) through DXVK, Venus, virglrenderer
and KosmicKrisp: where its GPU time goes. The short answer is in the
game's own shaders, made slower by how KosmicKrisp translates float math,
not in its render passes.

**What a frame is**, from a KosmicKrisp with counters and a per-encoder
log (an ad hoc build of our own, not in the tree, run with
`STEAM_VK_ICD` in `scripts/steam/run.sh`): ~126
Metal render encoders (DXVK's HUD says 85 render passes; the rest are its
clear-only passes and one-draw mip steps), ~15 compute encoders, ~720
draws, ~196 barriers. No render pass is split by KosmicKrisp's compute
work (no index unrolls: `KK_WORKAROUND_12` is off on macOS 27), none by a
barrier. DXVK asks STORE for every attachment, and nearly every barrier
it records is fragment work -> all shader stages, vertex included.

**The passes cost little.** In a microbenchmark (1920x1200, four color
attachments and D32S8, one draw a pass) a pass whose draw covers the
screen takes ~90 us of GPU time and one whose draw is a small triangle
~12 us: Apple's GPU loads and stores only the tiles a primitive touches.
Shared and private storage cost the same (KosmicKrisp's images live in
shared placement heaps). Not storing attachments a pass never wrote
halves a full-screen pass there (84 -> 37 us, colors; depth and stencil
made no difference), but in the game, switching that on and off every
15-20 s within one session (about a fifth of the stores went) showed no
reliable change in GPU time per frame; nor did loosening the ALL -> ALL
barrier KosmicKrisp puts at the end of every encoder so that a pass's
vertex work may overlap the previous one's fragment work.

**Where the time goes**, from Instruments' Metal System Trace
(`xctrace record --template 'Metal System Trace' --attach <render
server>`, with each encoder labelled with what it did): ~10.7 ms of GPU
work a frame. One compute encoder a frame, six of the game's dispatches
(screen-space effects at 1152x720 and 1920x1200), takes ~1.7 ms; alone,
its full-resolution dispatch (240x150 groups of 8x8) takes 0.83 ms and a
1152x720 one 0.26 ms. The G-buffer pass's fragment and vertex work take
~0.46 and ~0.34 ms, a one-draw full-screen pass 0.17 ms.

**Float math.** DXVK asks for `SignedZeroInfNanPreserve` in its shaders,
and KosmicKrisp honours it by emitting Metal's `precise::` functions
(`fma`, `fmin`/`fmax`, `sqrt`, `rsqrt`, `exp2`, `log2`, `pow`, `sin`,
`cos`, `floor`...: ~1,600 calls in the 21 compute shaders of a frame)
and a compare-and-select around each min and max to keep the sign of
zero. D3D asks for neither. With `MESA_KK_D3D_FLOAT=1`
(`gpu/kosmickrisp-macwl/0004`; `scripts/steam/run.sh` sets it, as it suits
D3D only, not every client of the render server; `=0` turns it off) min and max lose the select and those functions use
Metal's default versions; NaN and infinity still behave as the float
controls say (comparisons stay `math_mode(safe)`, the rest `relaxed`).
GPU time per encoder (two sessions before, one with the patch, two with
all fast math):

| | before | `MESA_KK_D3D_FLOAT` | all fast math |
|---|---|---|---|
| compute, 240x150 groups | 828, 834 us | 634 | 598, 592 |
| compute, 144x90 groups | 256, 268 | 153 | 154, 145 |
| G-buffer pass, fragment | 461, 473 | 369 | 390, 378 |
| G-buffer pass, vertex | 336, 358 | 244 | 256, 244 |
| one-draw full-screen pass | 169, 181 | 51 | 49, 45 |
| GPU per frame (vertex + fragment + compute) | 10.7 ms | 9.6 | 8.6 |

(Traced sessions, each dispatch in an encoder of its own.) "All fast
math" (every op without its float controls, an experiment only) gains
more but would let the compiler assume no NaN or infinity, which D3D
games do rely on.

**On the menu**, with the Nix-built KosmicKrisp, three runs each,
alternating `MESA_KK_D3D_FLOAT=0` and `=1`: 59.5, 57.1, 55.3 -> 61.9,
61.1, 58.1 frames a second (57.3 -> 60.4; each run with it beat the one
before it without), the GPU busy ~60% -> ~52% (`ioreg`'s Device
Utilization): 10.5 -> 8.7 ms of GPU time a frame. Other work on the Mac
held these runs to the CPU's pace (55-62 frames a second, against 66-90
earlier the same day), so the frame rate moved less than the GPU time;
where the GPU sets the pace, ~17% less of it is the gain.

**The GPU waits between frames.** In these sessions the GPU was busy
40-60% of the time; Metal's trace shows it idle for 1-6 ms before each
frame's first command buffer (the one opening with the frame's buffer
uploads): the CPU side, not the GPU, set the frame rate (66-90 frames a
second, against ~97 on 2026-11-26: the game had updated, and ran without
a Steam connection).

## Shared images, 2026-12-09

Wine shares a D3D11 or D3D12 texture between devices of a process (an
Unreal game's video frames, decoded on a D3D11 device of their own, drawn
by the game's) as winevulkan's VK_KHR_external_memory_win32 over an
optimal-tiling image with an opaque fd, kept in step by a keyed mutex: a
timeline semaphore shared the same way. Venus can do neither: it shares
an image only with explicit DRM-format-modifier tiling ("venus doesn't
support legacy tiling", as its renderer's memory is a dma-buf), and
exports semaphores only as sync files. Both checks are in the guest's
Mesa, so the fix is a guest Vulkan layer, `VK_LAYER_MACWL_shared_images`
(`gpu/sharedimages.c`, its manifest `gpu/sharedimages.json`), an implicit
one (`DISABLE_MACWL_SHARED_IMAGES=1` turns it off):

- **Images**: an optimal image made to share its memory (opaque fd or
  dma-buf) is made with the one modifier there is, linear, instead, as
  its format query and its memory requirements are asked; the layer
  enables VK_EXT_image_drm_format_modifier on each device. Optimal
  tiling's layout is the driver's own, and both ends of a share make
  theirs the same way, so they agree; the memory is then the blob that
  a dma-buf share already is.
- **Timeline semaphores**, within the process: an exportable one is
  created without the export, and its opaque fd is a memfd standing for
  it; a semaphore importing that memfd (known by its inode, which
  survives wineserver passing it along) joins it. Each member stays its
  own device's semaphore, and a value one reaches is signalled on the
  others: at once for a host signal, and for a queue's, by a thread that
  polls the pending values (one wait could hold up another that waits on
  it in turn) every 0.2 ms while there are any. Another process's import
  fails as before.

Test `images_and_semaphores_are_shared_between_devices`
(`gpu/shareimage.c`): every exportable format cleared on one device
reads back on the other, and a timeline semaphore's host and queue
signals cross both ways. Without the layer, no optimal format is
exportable and the semaphore isn't.

## A queue idle for 2 GiB of commands, 2026-12-11

PUKEY GODDESS SHOT TRICK lost its GPU five minutes in: `vkr_ring_thread:
ring seqno(546717980) unable to reach wait seqno(1180043644)`, and the
context dropped. Venus's ring positions are 32-bit counts of the bytes
sent. A submission of only a fence, which `vkQueueWaitIdle` is, sends no
command: it waits for the position of the queue's last real submission,
however old. Between 2 and 4 GiB behind, that position compares as ahead
of the ring, and virglrenderer takes the wait for an invalid one, fatal
to the context. A game needs a queue it seldom uses beside a busy one in
the same instance, or a long enough pause of one.

The guest stores the ring's tail before it asks for a wait, so a position
past the tail is always an old one, long reached:
`vkr_context_wait_ring_seqno` returns at once for it. Test
`a_queue_idle_for_gigabytes_of_commands_can_be_waited_on`
(`gpu/ringwrap.c`: 3 GiB of descriptor updates between a submission and
the wait for its queue, under 2 s), which lost the context before.

## Sources

- KosmicKrisp: Mesa's docs (`docs/drivers/kosmickrisp.rst`, and its
  workarounds page); Khronos, "KosmicKrisp achieves Vulkan 1.4
  conformance on Apple silicon"; Phoronix (July and October 2026; the
  October piece read only as a search snippet).
- MoltenVK: KhronosGroup/MoltenVK issue #1588 (transform feedback).
- steamac (github.com/fxgl/steamac, wiki): DXVK → Venus → virglrenderer →
  KosmicKrisp under libkrun on an M1 Max; its numbers (DXVK over Venus
  133–139 fps against 115 for a remoted Metal layer at 2000 draws, 44–50
  against 100 fill-bound) are one source, not checked.
- Mesa source: `src/virtio/vulkan` (`vn_renderer_virtgpu.c`, `vn_wsi.c`,
  `vn_sync.c`, `vn_common.c`, `vn_device_memory.c`, `vn_ring.c`),
  `src/vulkan/wsi` (`wsi_common.c`, `wsi_common_drm.c`,
  `wsi_common_wayland.c`), `src/kosmickrisp`.
- virglrenderer source: `server/render_worker.c`, `src/venus/`
  (`vkr_physical_device.c/.h`, `vkr_device_memory.c`, `vkr_queue.c`,
  `vkr_ring.c`, `vkr_image.c`).

## Open questions

- Whether nixpkgs' Mesa builds Venus and Zink for aarch64-linux by default
  (it should: `vulkanDrivers` includes `virtio`).
- Whether the shell should sample the client's buffer directly or a
  helper-made IOSurface for full-screen clients (spike 4).
- GBM: Mesa's GBM on a virtio-gpu node without a display (render node
  only) is what nested Hyprland would use. Since 2026-11-24 ("Real
  apps") linear buffers allocate, export and import, between processes
  too; others can't be exported without DRM format modifiers.
