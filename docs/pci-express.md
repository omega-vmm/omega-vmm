# PCI Express

## Hierarchy

A VM has root ports, and switches below them. Every port is a native hot-plug
slot. Fill and empty slots while the VM runs with `omega-remote plug` and
`omega-remote unplug`. Plugging into an occupied slot swaps the device: its
link goes down, and the new device's comes up once the guest has powered the
slot off and on.

As firmware would, omega-vmm shares the 64-bit memory of the guest's address
space equally among the root ports before the guest boots, so that a switch
plugged in later has room for a device in each of its slots. A device's
64-bit, prefetchable BARs must fit in its root port's share.

## Errors

Every port supports Advanced Error Reporting. If the process that serves a
device dies, the guest sees a surprise removal and a Surprise Down error.
`omega-remote inject-error` makes a port report an error of your choice, to
test how a driver recovers.

## SR-IOV

SR-IOV works with ARI and ACS, and the guest's own driver enables the virtual
functions. See [`examples/sriov.sh`](../examples/sriov.sh).

## Peer-to-peer DMA

Packets are routed as PCI Express specifies: by address and ACS through
switches, by Requester ID on the way back, and through the Root Complex and
its IOMMU. Linux can use a device's Controller Memory Buffer as p2pmem.

## IOMMU

Set `iommu=on` on a root port to put the devices below it behind an IOMMU.
The default is virtio-iommu. On x86-64, `--iommu intel` emulates Intel VT-d
instead, and devices on a PCIe link can then use Address Translation
Services.

## PCIe links

A device can run in another process, or on another host, and exchange
transaction layer packets with its port over a Unix socket or TCP. As in
hardware, the device keeps its own configuration space, BARs and MSI-X table.

[ohm](https://github.com/omega-vmm/ohm) provides devices that connect this
way, or over vfio-user. [`examples/hotplug.sh`](../examples/hotplug.sh) plugs
one into a running VM.

## Passthrough

On Linux, omega-vmm passes through host devices bound to `vfio-pci`, using
VFIO and iommufd, and devices served over vfio-user.

To bind a device, which takes it and the rest of its IOMMU group from the host:

```sh
sudo tools/vfio-bind.sh 0000:01:00.0      # -u gives it back
target/release/omega-vmm --vfio device=0000:01:00.0 ...
```

To plug one into a running VM, start the VM with `--shared-memory`. Guest
memory then does not use huge pages.
