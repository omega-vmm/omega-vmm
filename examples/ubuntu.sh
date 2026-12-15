#!/bin/sh
# Ubuntu's cloud image, from tools/fetch.sh ubuntu, booted with its own
# kernel and initrd from a copy of its disk, grown to 10G; log in as ubuntu,
# password ubuntu. Ctrl-A x quits, and the copy is thrown away.
# More arguments go to omega-vmm:
#   examples/ubuntu.sh --net tap=omega-tap0
set -eu
cd "$(dirname "$0")/.."
PATH=$PWD/target/release:$PATH
image=build/cloudimg
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
trap 'exit 1' HUP INT TERM

cp --reflink=auto --sparse=always "$image/disk.raw" "$tmp/disk.raw"
truncate -s 10G "$tmp/disk.raw"
cloud-localds "$tmp/seed.img" examples/ubuntu-user-data
# Without a NIC, nothing waits for the network.
omega-vmm --kernel "$image/vmlinuz" --initramfs "$image/initrd" --cpus 2 --memory 2G \
    --cmdline "console=ttyS0 root=LABEL=cloudimg-rootfs ro systemd.mask=systemd-networkd-wait-online.service" \
    --root-port id=rp0 --root-port id=rp1 \
    --disk path="$tmp/disk.raw",bus=rp0 --disk path="$tmp/seed.img",readonly=on,bus=rp1 \
    "$@"
