# omega-vmm

A virtual machine monitor for Linux guests on KVM, in Rust, built on
[rust-vmm](https://github.com/rust-vmm) crates, that gives its guests a PCI
Express fabric. x86-64.

```sh
omega-vmm --kernel bzImage --initramfs root.cpio --cpus 4 --memory 2G \
    --disk path=disk.img --net tap=tap0 --vsock cid=3,socket=/tmp/vm.sock
```

## Features

- **Boot**: a bzImage and initramfs, booted directly; hardware-reduced
  ACPI.
- **CPUs and memory**: sockets, dies, cores and threads; NUMA nodes with
  their distances.
- **Nested virtualization**: a guest runs KVM guests of its own, and
  passes them its devices, where the host's KVM allows it; `--nested on`
  insists, and `--nested off` keeps the guest from it.
- **Devices**: a 16550 serial port; virtio-net on a tap, multi-queue,
  with checksum and segmentation offloads; virtio-blk on io_uring,
  multi-queue; virtio-vsock on Unix sockets; virtio-console;
  virtio-iommu or Intel VT-d.
- **Passthrough**: host PCI functions bound to vfio-pci, through VFIO and
  iommufd; devices served over vfio-user. Plugging one into a running VM
  takes `--shared-memory`, without which RAM has huge pages.
- **Control**: a REST API on a Unix socket, and `omega-remote` to use it.
  `omega-remote shutdown` presses the power button. A guest that resets
  boots again, unless `--no-reboot`.
  `GET /v1/metrics` is for Prometheus: KVM's statistics, how long vCPU
  exits and disk requests took, the traffic of network devices, disks and
  virtqueues, PCI Express errors, DMA an IOMMU refused, and reboots.
  A VM is JSON that `--config` takes and `omega-remote info` prints.
- **Isolation**: a seccomp filter for each thread, by its work.

## PCI Express

Where most VMMs give the guest one flat PCI bus, omega-vmm gives it a PCI
Express fabric:

- **Hierarchy**: root ports and switches, each port a native hot-plug
  slot that `omega-remote plug` and `unplug` fill and empty. `plug` into
  an occupied slot swaps its card: its link goes down, and comes up to
  the new one once the guest has powered the slot off and on.
- **Errors**: Advanced Error Reporting in every port. A device server
  that dies is a surprise removal and a Surprise Down error, and
  `omega-remote inject-error` has a port detect any error it could.
- **SR-IOV**: ARI and ACS, with VFs the guest's own driver enables.
- **Peer-to-peer**: TLPs route as in PCI Express: by address and ACS
  through switches, by Requester ID back, and through the Root Complex
  and its IOMMU. A device's Controller Memory Buffer is Linux's p2pmem.
- **IOMMU**: virtio-iommu, or with `--iommu intel` a VT-d remapping
  unit, for the devices below each root port with `iommu=on`. Under
  VT-d, a device on a PCIe link may use Address Translation Services.
- **PCIe link**: a device in another process, or on another host,
  exchanging TLPs with its port over a Unix socket or TCP. It keeps its
  own configuration space, BARs and MSI-X table, as hardware does. The
  chips of [ohm](https://github.com/omega-vmm/ohm) are served this way, or over vfio-user.

## Build

```sh
sudo apt install $(cat apt-requirements.txt)    # and rustup
make vmm guest
```

## Run

A kernel and an initramfs, the guest's whole root file system in memory:

```sh
target/release/omega-vmm --kernel build/vmlinuz --initramfs build/guest.cpio
```

Ubuntu's cloud image, its root file system on a disk: `make ubuntu`
fetches it and runs [`examples/ubuntu.sh`](examples/ubuntu.sh).
[`examples/`](examples) also has SR-IOV, hot-plug and a VM from JSON, with
[ohm](https://github.com/omega-vmm/ohm)'s accel0 on `PATH`. Ctrl-A x quits.

## Tests

```sh
make test                  # the hierarchy, IOMMUs, devices, conformance; no VM
make fuzz                  # what a guest or a linked device controls, with cargo-fuzz
make prove                 # proofs of the bit-level PCI Express code, with Kani
make e2e                   # CPU topology and NUMA, the VMM's virtio devices
make nested-e2e            # guests of a guest, with a device passed through
make bench BASE=omega-vmm  # how fast the virtio devices are, beside another build's
make ubuntu-e2e            # Ubuntu's cloud image, checked by cloud-init
sudo tools/vfio-bind.sh 0000:01:00.0
make vfio-e2e DEVICE=0000:01:00.0  # a host GPU through NVIDIA's driver
```

## Layout

The crates, by domain, as [rust-vmm](https://github.com/rust-vmm/rust-vmm)'s:

| | |
| --- | --- |
| [`pci/`](pci) | PCI Express: the specification, the PCIe link, interrupts, the hierarchy, a host's side of a function |
| [`virtio/`](virtio) | virtio: the specification, a driver and conformance suite, the VMM's devices |
| [`vfio/`](vfio) | functions bound to vfio-pci, and over vfio-user |
| [`iommu/`](iommu) | Intel VT-d |
| [`net/`](net) | tap interfaces |
| [`nvme/`](nvme) | the NVM Express specification |
| [`vmm/`](vmm) | `omega-vmm`, `omega-remote` with the VM's JSON, and the seccomp filters |
| [`e2e/`](e2e) | the guest image's tests, and their runner, a library too |
| [`fuzz/`](fuzz) | fuzz targets for the link, the hierarchy, virtio and VT-d |
| [`tools/`](tools), [`examples/`](examples) | the scripts the Makefile runs; VMs to try |

## License

[Apache-2.0](LICENSE).
