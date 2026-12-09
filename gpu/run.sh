#!/bin/sh
# Run a Linux program under macwl-run with the GPU (docs/gpu.md, step 2):
# /dev/dri/renderD128, Venus's virtio-gpu node, for Mesa's Venus driver
# (and Zink on it, for GL and GLES). The guest's Mesa is nixpkgs' for
# aarch64-linux unless MACWL_ENV_VK_ICD_FILENAMES says otherwise.
#
#   gpu/run.sh vulkaninfo --summary
set -eu
here=$(cd "$(dirname "$0")" && pwd)
gpu_env=$("$here/build.sh")
eval "$gpu_env"
if [ -z "${MACWL_ENV_VK_ICD_FILENAMES:-}" ]; then
    [ -e "$here/../target/gpu/roots/linux-mesa" ] || nix build --max-jobs 0 --out-link "$here/../target/gpu/roots/linux-mesa" nixpkgs#legacyPackages.aarch64-linux.mesa.out >&2
    mesa=$(readlink "$here/../target/gpu/roots/linux-mesa")
    export MACWL_ENV_VK_ICD_FILENAMES=$mesa/share/vulkan/icd.d/virtio_icd.aarch64.json
    # GL and GLES (EGL through libglvnd, and GBM): what NixOS's
    # /run/opengl-driver would hold. (macwl-run picks Zink for Mesa's loader.)
    export MACWL_ENV___EGL_VENDOR_LIBRARY_FILENAMES=${MACWL_ENV___EGL_VENDOR_LIBRARY_FILENAMES-$mesa/share/glvnd/egl_vendor.d/50_mesa.json}
    export MACWL_ENV_GBM_BACKENDS_PATH=${MACWL_ENV_GBM_BACKENDS_PATH-$mesa/lib/gbm}
fi
exec "$here/../target/debug/macwl-run" "$@"
