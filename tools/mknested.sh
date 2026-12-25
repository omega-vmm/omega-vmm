#!/bin/bash
# What a guest needs to run a guest of its own, as an image to load after
# build/guest.cpio: KVM's modules, omega-vmm, and in /nested the kernel and
# build/guest.cpio itself.
set -euo pipefail

out=${1:?usage: $0 <out.cpio>}
top=$(cd "$(dirname "$0")/.." && pwd)
source "$top/versions.env"
kroot=$top/build/kernel/$KVER/root
root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT

mkdir -p "$root"/{bin,lib/modules,nested}
musl=x86_64-unknown-linux-musl
cargo build --release --quiet -p omega-vmm --target $musl --manifest-path "$top/Cargo.toml"
cp "$top/target/$musl/release/omega-vmm" "$root/bin/"
cp "$top/build/vmlinuz" "$top/build/guest.cpio" "$root/nested/"
# Numbered in load order, after the guest image's. The CPU refuses the other
# vendor's.
n=90
for m in kvm_amd kvm_intel; do
    for ko in $(modprobe -d "$kroot" -S "$KVER" --show-depends "$m" | awk '$1 == "insmod" { print $2 }'); do
        name=$(basename "$ko" .ko.zst)
        compgen -G "$root/lib/modules/*-$name.ko" >/dev/null && continue
        zstd -qdc "$ko" > "$root/lib/modules/$n-$name.ko"
        n=$((n + 1))
    done
done

mkdir -p "$(dirname "$out")"
(cd "$root" && find . | "$top/build/bin/busybox" cpio -o -H newc 2>/dev/null) > "$out"
