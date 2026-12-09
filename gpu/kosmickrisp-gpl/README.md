# KosmicKrisp graphics pipeline libraries (work in progress)

Applied by `gpu/kosmickrisp-main.nix` after `kosmickrisp-transform-feedback/`
and `kosmickrisp-macwl/`, and off unless `MESA_KK_GPL=1` (which
`scripts/steam/run.sh` sets): unset, the driver is as it was without the
series (VK_EXT_vertex_input_dynamic_state is gated on it too). With it, DXVK
compiles a new pipeline's shaders on its own threads, each on its own Venus
ring, as libraries ahead of the draw, and links them when drawn, instead of
compiling the whole pipeline at the draw on Venus's one primary ring.

- 0001: timing instrumentation (`KK_TIMING=1`; `KK_NONCE=`, `KK_NONCE_AIR=`
  bust Metal's caches). Off unless set; the later patches are written on it.
- 0002-0007: Mesa MR 45831 (Draft, "kk: support
  VK_EXT_vertex_input_dynamic_state", Nilton Perim Neto), the two conflicts
  with our transform feedback patches resolved.
- 0008: VK_EXT_graphics_pipeline_library (`kk_gpl.c`): library stages
  compiled without the other libraries' state, to AIR at library time;
  render pipelines linked at draw time with fixed-function blending. A link
  Metal refuses fails the command buffer and skips the draw; it's kept, as
  Metal would refuse it again (a try is a compile at the draw). Metal
  takes a point size only when drawing points and a depth only with a depth
  attachment, which a library doesn't know: a library stage's MSL has them
  under a macro, and the first link drawing points (vertex) or without a
  depth attachment (fragment) compiles the other variant. Also gates 0007's
  VK_EXT_vertex_input_dynamic_state on `MESA_KK_GPL`.
- 0009: libraries with tessellation, a GS or transform feedback compile when
  linked (a runtime op), instead of failing (which Venus turned into a lost
  context).
- 0010: the runtime tells the driver a compile is for a library or a fast
  link (`vk_shader_compile_info::separate`, hashed into the shader key);
  library compiles leave blending, write masks and alpha to coverage to the
  link.
- 0011: a linked pipeline drawing without attachments takes its sample count
  from the dynamic state. `KK_GPL_DEBUG=1` logs compiles, creations and
  links.

CTS (dEQP-VK 1.4.6.1 in the guest through Venus; before the point size,
depth and failed link changes above, not run again since):
`pipeline.pipeline_library.graphics_library.*` 98 pass, 0 fail, 13 not
supported (mesh shaders). The wider `fast_linked_library` set: 371 pass, 2
fail (`empty_fs.primitive_discard`, `empty_fs.masked_samples`: a linked
pipeline without a fragment shader gets a bare empty fragment function,
without the state-dependent lowering the monolithic one has).

Still to do: compile each library's GPU code at library time too (a link is
30-60 ms now, most of it Metal's backend); the two `empty_fs` failures; logic
ops and emulated formats in linked pipelines (drawn without, with a warning);
a library fragment shader's output types forced to its attachments' formats
(it doesn't know them; should Metal refuse a link where they differ, the
draw is skipped).

Deadlock (Proton, DXVK) plays with it. Its first launch on a new build is a
cold compile of every pipeline it has cached, minutes long.
