#!/bin/bash
# The guest image: busybox, crates/e2e-guest/init, the e2e tests as e2e-guest and
# guest-agent, and the kernel modules crates/e2e-guest/kernel-modules names, of
# the kernel most tests boot or with p2p, of `tools/fetch.sh p2p`'s.
set -euo pipefail

out=${1:?usage: $0 <out.cpio> [p2p]}
top=$(cd "$(dirname "$0")/.." && pwd)
source "$top/tools/common.sh"
if [[ ${2:-} == p2p ]]; then
    KVER=$P2P_KVER
    kroot=$top/build/kernel/$KVER/root
fi
root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT

mkdir -p "$root"/{bin,dev,proc,sys,tmp,lib/modules}
cp "$top/build/bin/busybox" "$root/bin/busybox"
bin=$(build_guest guest-agent e2e-guest)
cp "$bin"/{guest-agent,e2e-guest} "$root/bin/"
# For a guest with a system of its own.
cp "$bin/guest-agent" "$top/build/"
install -m 755 "$top/crates/e2e-guest/init" "$root/init"
# Numbered in load order, with what they depend on, so that the modules of
# an image loaded over this one, which keep their names, load after them.
# kernel-modules has irqbypass, which vfio_pci needs, for its place in that
# order, which depmod would give it.
# shellcheck disable=SC2046 # A name a line.
install_modules "$root/lib/modules" 0 $(cat "$top/crates/e2e-guest/kernel-modules")
initramfs "$root" "$out"
