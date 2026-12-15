#!/bin/bash
# The guest image: busybox, e2e/guest/init, the e2e tests as e2e-guest, and
# the kernel modules of every chip and of the tests.
set -euo pipefail

out=${1:?usage: $0 <out.cpio>}
top=$(cd "$(dirname "$0")/.." && pwd)
source "$top/versions.env"
busybox=$top/build/bin/busybox
root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT

mkdir -p "$root"/{bin,dev,proc,sys,lib/modules}
cp "$busybox" "$root/bin/busybox"
musl=x86_64-unknown-linux-musl
cargo build --release --quiet -p e2e-guest --target $musl --manifest-path "$top/Cargo.toml"
cp "$top/target/$musl/release/e2e-guest" "$root/bin/"
install -m 755 "$top/e2e/guest/init" "$root/init"
# Modules from drivers/ keep their names, so a later initramfs can replace
# them; in-tree ones, with what they depend on, are numbered in load order.
kroot=$top/build/kernel/$KVER/root
n=0
for m in $(cat "$top"/chips/*/kernel-modules "$top"/e2e/guest/kernel-modules); do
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
