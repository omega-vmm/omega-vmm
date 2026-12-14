#!/bin/bash
# NVIDIA's driver for the guest, as an image to load after build/guest.cpio:
# its open kernel module built for the guest's kernel, the GSP firmware, and
# nvidia-smi with the glibc it needs.
set -euo pipefail

out=${1:?usage: $0 <out.cpio>}
top=$(cd "$(dirname "$0")/.." && pwd)
source "$top/versions.env"
dist=$top/build/nvidia/dist
kroot=$top/build/kernel/$KVER/root
make -C "$dist/kernel-open" -j"$(nproc)" --quiet modules \
    SYSSRC="$top/build/kernel/$KVER/build" CC=x86_64-linux-gnu-gcc-13 \
    >"$top/build/nvidia/modules.log" 2>&1 || { cat "$top/build/nvidia/modules.log"; exit 1; }
root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT

# The guest's init loads lib/modules/*.ko in order: ecc, which nvidia needs,
# then nvidia.
lib=$root/usr/lib/x86_64-linux-gnu
mkdir -p "$root"/{bin,lib/modules,lib/firmware/nvidia/"$NVIDIA_VERSION",lib64} "$lib"
for ko in $(modprobe -d "$kroot" -S "$KVER" --show-depends ecc | awk '$1 == "insmod" { print $2 }'); do
    zstd -qdc "$ko" > "$root/lib/modules/$(basename "$ko" .ko.zst).ko"
done
cp "$dist/kernel-open/nvidia.ko" "$root/lib/modules/"
cp "$dist"/firmware/gsp_*.bin "$root/lib/firmware/nvidia/$NVIDIA_VERSION/"
cp "$dist/nvidia-smi" "$root/bin/"
cp "$dist/libnvidia-ml.so.$NVIDIA_VERSION" "$lib/libnvidia-ml.so.1"
glibc=$dist/libc6/usr/lib/x86_64-linux-gnu
cp "$glibc"/{libc.so.6,libm.so.6,libpthread.so.0,libdl.so.2,librt.so.1} "$lib/"
cp "$glibc/ld-linux-x86-64.so.2" "$root/lib64/"
ln -s ../usr/lib/x86_64-linux-gnu "$root/lib/x86_64-linux-gnu"

mkdir -p "$(dirname "$out")"
(cd "$root" && find . | "$top/build/bin/busybox" cpio -o -H newc 2>/dev/null) > "$out"
