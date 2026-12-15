#!/bin/sh
# Empty hot-plug slots, and a chip to plug into one. From another terminal:
#   omega-remote --api-socket /tmp/omega-vmm.sock ports
#   omega-remote --api-socket /tmp/omega-vmm.sock plug rp0 --pcie-link addr=tcp:127.0.0.1:5000
#   omega-remote --api-socket /tmp/omega-vmm.sock unplug rp0
# or plug a switch with the chip in its first port:
#   omega-remote --api-socket /tmp/omega-vmm.sock plug rp1 \
#       --switch id=sw0,ports=2 --pcie-link addr=tcp:127.0.0.1:5000,bus=sw0.0
cd "$(dirname "$0")/.."
PATH=$PWD/target/release:$PATH
trap 'kill $(jobs -p) 2>/dev/null' EXIT

omega-accel0 --pcie-link tcp:127.0.0.1:5000 2>build/accel0-hot.log &
omega-vmm --kernel build/vmlinuz --initramfs build/guest.cpio \
    --api-socket /tmp/omega-vmm.sock \
    --root-port id=rp0 --root-port id=rp1
