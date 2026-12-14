#!/bin/bash
# Gives a PCI function, and the rest of its IOMMU group, to vfio-pci, and the
# user who ran sudo /dev/iommu and their VFIO devices; -u gives them back to
# their own drivers.
#   sudo tools/vfio-bind.sh 0000:01:00.0
set -euo pipefail

release=
[[ ${1:-} == -u ]] && { release=1; shift; }
dev=/sys/bus/pci/devices/${1:?usage: $0 [-u] DOMAIN:BUS:DEVICE.FUNCTION}
modprobe iommufd
modprobe vfio-pci
for f in "$dev"/iommu_group/devices/*; do
    bdf=${f##*/}
    [[ -e $f/driver ]] && echo "$bdf" > "$f/driver/unbind"
    if [[ $release ]]; then
        echo > "$f/driver_override"
    else
        echo vfio-pci > "$f/driver_override"
    fi
    echo "$bdf" > /sys/bus/pci/drivers_probe
    if [[ ! $release ]]; then
        cdev=$(ls "$f/vfio-dev")
        chown "${SUDO_USER:-root}" /dev/iommu "/dev/vfio/devices/$cdev"
    fi
    echo "$bdf: $(basename "$(readlink "$f/driver")")"
done
