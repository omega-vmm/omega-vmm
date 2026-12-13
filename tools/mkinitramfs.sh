#!/bin/bash
# The guest image: busybox, guest/init, every chip's kernel modules, and
# the e2e tests, each chip's and the VMM's, in /usr/share/e2e.
set -euo pipefail

out=${1:?usage: $0 <out.cpio>}
top=$(cd "$(dirname "$0")/.." && pwd)
source "$top/versions.env"
busybox=$top/build/bin/busybox
root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT

mkdir -p "$root"/{bin,dev,proc,sys,lib/modules,usr/share/e2e}
cp "$busybox" "$root/bin/busybox"
install -m 755 "$top/guest/init" "$root/init"
install -m 644 "$top/guest/e2e.sh" "$root/lib/e2e.sh"
install -m 644 "$top/vmm/tests/e2e.sh" "$root/usr/share/e2e/vmm.sh"
for chip_dir in "$top"/chips/*; do
    install -m 644 "$chip_dir/tests/e2e.sh" "$root/usr/share/e2e/${chip_dir##*/}.sh"
done
# Modules from drivers/ keep their names, so a later initramfs can replace
# them; in-tree ones, with what they depend on, are numbered in load order.
kroot=$top/build/kernel/$KVER/root
n=0
for m in $(cat "$top"/chips/*/kernel-modules); do
    if [[ -d $top/drivers/$m ]]; then
        cp "$top/drivers/$m/$m.ko" "$root/lib/modules/"
        continue
    fi
    for ko in $(modprobe -d "$kroot" -S "$KVER" --show-depends "$m" | awk '$1 == "insmod" { print $2 }'); do
        name=$(basename "$ko" .ko.zst)
        compgen -G "$root/lib/modules/*-$name.ko" >/dev/null && continue
        zstd -qdc "$ko" > "$root/lib/modules/$(printf %02d $n)-$name.ko"
        n=$((n + 1))
    done
done

mkdir -p "$(dirname "$out")"
(cd "$root" && find . | "$busybox" cpio -o -H newc) > "$out"
