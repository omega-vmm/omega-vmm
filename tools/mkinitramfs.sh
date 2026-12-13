#!/bin/bash
set -euo pipefail

chip=${1:?usage: $0 <chip> <out.cpio>}
out=${2:?usage: $0 <chip> <out.cpio>}
top=$(cd "$(dirname "$0")/.." && pwd)
source "$top/versions.env"
chip_dir=$top/chips/$chip
[[ -d $chip_dir ]] || { echo "no chip $chip" >&2; exit 2; }
busybox=$top/build/bin/busybox
root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT

mkdir -p "$root"/{bin,dev,proc,sys,lib/modules,usr/share/e2e}
cp "$busybox" "$root/bin/busybox"
install -m 755 "$top/guest/init" "$root/init"
install -m 644 "$top/guest/e2e.sh" "$root/lib/e2e.sh"
install -m 644 "$chip_dir/tests/e2e.sh" "$root/usr/share/e2e/$chip.sh"
# Modules from drivers/ keep their names, so `tools/boot --module` can replace
# them; in-tree ones, with what they depend on, are numbered in load order.
kroot=$top/build/kernel/$KVER/root
n=0
while read -r m; do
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
done < "$chip_dir/kernel-modules"

mkdir -p "$(dirname "$out")"
(cd "$root" && find . | "$busybox" cpio -o -H newc) > "$out"
