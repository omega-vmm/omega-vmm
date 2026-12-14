#!/bin/sh
# accel0 as an SR-IOV PF with two VFs, each VF its own server, behind a
# switch. In the guest, enable the VFs:
#   echo 2 > /sys/bus/pci/devices/0000:03:00.0/sriov_numvfs
cd "$(dirname "$0")/.."
PATH=$PWD/target/release:$PATH
run=$(mktemp -d /tmp/omega.XXXXXX)
trap 'kill $(jobs -p) 2>/dev/null; rm -rf "$run"' EXIT

for f in pf vf0 vf1; do
    vfio-user-accel0 --socket "$run/$f.sock" 2>"build/accel0-$f.log" &
done
omega-vmm --kernel build/vmlinuz --initramfs build/guest.cpio \
    --root-port id=rp0 \
    --switch id=sw0,bus=rp0,ports=2 \
    --vfio-user socket="$run/pf.sock",bus=sw0.0,vfs="$run/vf0.sock:$run/vf1.sock"
