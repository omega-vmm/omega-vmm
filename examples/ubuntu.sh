#!/bin/sh
# Ubuntu's cloud image, from tools/fetch.sh ubuntu, booted with its own
# kernel and initrd from a copy of its disk, grown to 10G; log in as ubuntu,
# password ubuntu. Ctrl-A x quits, and the copy is thrown away.
# More arguments go to omega-vmm:
#   examples/ubuntu.sh --net tap=omega-tap0
#   examples/ubuntu.sh --net socket=/tmp/net.sock    # as docs/networking.md says
set -eu
cd "$(dirname "$0")/.."
PATH=$PWD/target/release:$PATH
image=build/cloudimg
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
trap 'exit 1' HUP INT TERM

if [ "$(uname)" = Darwin ]; then
    # A clone, which keeps the holes.
    cp -c "$image/disk.raw" "$tmp/disk.raw"
    mkdir "$tmp/seed"
    cp examples/ubuntu-user-data "$tmp/seed/user-data"
    echo "instance-id: omega" > "$tmp/seed/meta-data"
    hdiutil makehybrid -quiet -iso -joliet -default-volume-name cidata \
        -o "$tmp/seed.iso" "$tmp/seed"
    mv "$tmp/seed.iso" "$tmp/seed.img"
else
    cp --reflink=auto --sparse=always "$image/disk.raw" "$tmp/disk.raw"
    cloud-localds "$tmp/seed.img" examples/ubuntu-user-data
fi
truncate -s 10G "$tmp/disk.raw"
# Without a NIC, nothing waits for the network.
omega-vmm --kernel "$image/vmlinuz" --initramfs "$image/initrd" --cpus 2 --memory 2G \
    --cmdline "console=ttyS0 root=LABEL=cloudimg-rootfs ro systemd.mask=systemd-networkd-wait-online.service" \
    --root-port id=rp0 --root-port id=rp1 \
    --disk path="$tmp/disk.raw",bus=rp0 --disk path="$tmp/seed.img",readonly=on,bus=rp1 \
    "$@"
