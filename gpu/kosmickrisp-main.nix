# KosmicKrisp (and the rest of nixpkgs' macOS Mesa) from Mesa main, for
# geometry shaders and custom border colours (docs/gpu.md). Mesa main dropped
# some of the options nixpkgs passes, and looks for clang's libraries in
# LLVM's libdir only.
let
  pkgs = import (builtins.getFlake "nixpkgs") {};
  lib = pkgs.lib;
  rev = "c9ce420e39bc5d97d3e54ef54ec9603a45772bb2";
in pkgs.mesa.overrideAttrs (o: let
  clangFlag = lib.findFirst (f: lib.hasPrefix "-Dclang-libdir=" f) null o.mesonFlags;
  clangLib = lib.removePrefix "-Dclang-libdir=" clangFlag;
in {
  version = "27.0.0-devel";
  src = pkgs.fetchurl {
    url = "https://gitlab.freedesktop.org/mesa/mesa/-/archive/${rev}/mesa-${rev}.tar.gz";
    hash = "sha256-MJ2nLRjO8UAAOP/0j/RHw9oG271Itw1q8NcKcSh6XGk=";
  };
  # VK_EXT_transform_feedback for KosmicKrisp (ours, a series meant for
  # upstream; Zink needs it for GL 3.x and GLES 3).
  # Then ours alone (gpu/kosmickrisp-macwl/: importing a Metal texture as
  # a dedicated image's memory, for drawing into the shell's drawable;
  # linear color attachments; fillModeNonSolid; D3D's float rules).
  # Then graphics pipeline libraries (gpu/kosmickrisp-gpl/, work in
  # progress, on with MESA_KK_GPL=1, as is the vertex input dynamic state
  # they bring; without it the driver is as it was).
  patches = let dir = d: map (p: d + "/${p}") (builtins.sort builtins.lessThan (builtins.filter (f: lib.hasSuffix ".patch" f) (builtins.attrNames (builtins.readDir d))));
    in dir ./kosmickrisp-transform-feedback ++ dir ./kosmickrisp-macwl ++ dir ./kosmickrisp-gpl;
  # Options main no longer has.
  mesonFlags = builtins.filter (f: f != clangFlag)
    (map (f: if lib.hasPrefix "-Dvulkan-layers" f then "-Dvulkan-layers=" else f) o.mesonFlags);
  postPatch = (o.postPatch or "") + ''
    substituteInPlace meson.build --replace-quiet "dirs : llvm_libdir, required" "dirs : [llvm_libdir, '${clangLib}'], required"
  '';
})
