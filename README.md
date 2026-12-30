# omega-vmm

omega-vmm is an open source virtual machine monitor that gives its guests a
real PCI Express fabric. It runs Linux guests on KVM and on Apple's
Hypervisor.framework, and is written in Rust on top of the
[rust-vmm](https://github.com/rust-vmm) crates.

## Why omega-vmm?

Most VMMs put every device on one flat PCI bus. That is enough to boot a
guest, but not to exercise the hardware and drivers that depend on how PCI
Express behaves: accelerators behind switches, peer-to-peer DMA, hot-plug,
SR-IOV and error recovery.

omega-vmm models the fabric itself. Guests see root ports and switches,
devices come and go while the VM runs, and errors are reported as hardware
reports them. A device can even live in another process, or on another
machine, and exchange PCI Express packets with the guest over a socket.

## Features

- **PCI Express**: switches, native hot-plug, Advanced Error Reporting,
  SR-IOV and [peer-to-peer DMA](docs/pci-express.md#peer-to-peer-dma) between
  devices of some kinds
- **Virtio devices**: network, block, vsock, console and rng
- **Shared directories**: virtio-fs, served by virtiofsd over vhost-user
- **IOMMU**: virtio-iommu, or an emulated Intel VT-d
- **Device passthrough**: VFIO and vfio-user
- **CPU and memory topology**: sockets, dies, cores, threads and NUMA nodes
- **Memory hot-plug**: a running guest's memory grows and
  [shrinks](docs/management.md#memory-hot-plug), with virtio-mem
- **Nested virtualization**: guests can run VMs of their own
- **Management**: a REST API, a command-line client and Prometheus metrics
- **Sandboxing**: a seccomp filter for each thread

Not every feature is available on every host. See
[platform support](docs/platforms.md) for the details.

## Supported platforms

| Host | Hypervisor | Guest |
| --- | --- | --- |
| Linux on x86-64 | KVM | Linux on x86-64 |
| Linux on arm64 | KVM | Linux on arm64 |
| macOS 15 or later on Apple silicon | Hypervisor.framework | Linux on arm64 |

## Getting started

Install [Rust](https://rustup.rs) and the build dependencies:

```sh
sudo apt install $(cat apt-requirements.txt)   # Debian and Ubuntu
brew install zstd                              # macOS, with Xcode's command line tools
```

Then build omega-vmm and boot an Ubuntu cloud image:

```sh
git clone https://github.com/omega-vmm/omega-vmm
cd omega-vmm
cargo xtask ubuntu
```

Log in as `ubuntu` with the password `ubuntu`. Press Ctrl-A x to quit.

To boot a kernel and disk of your own, with a bzImage on x86-64 or an Image on
arm64:

```sh
target/release/omega-vmm \
    --kernel path/to/kernel \
    --initramfs initrd.img \
    --cmdline "console=ttyS0 root=/dev/vda1" \
    --cpus 4 \
    --memory 2G \
    --disk path=disk.img
```

`omega-vmm --help` lists every option, and [`examples/`](examples) has
scripts for SR-IOV, hot-plug and VMs described in JSON.

## Documentation

- [Platform support](docs/platforms.md)
- [PCI Express](docs/pci-express.md)
- [Networking](docs/networking.md)
- [Sharing directories](docs/sharing.md)
- [Managing a VM](docs/management.md)
- [Testing](docs/testing.md)

## Repository layout

The crates are in [`crates/`](crates), each in a directory of its name:

| Crates | Contents |
| --- | --- |
| `omega-vmm`, `omega-remote` | The VMM, and its command-line client |
| `vm-config` | A VM as JSON or flags describe it |
| `machine` | The machines of both architectures: address maps, ACPI and how Linux boots |
| `hypervisor` | KVM and Hypervisor.framework, and the threads that run vCPUs |
| `pci` | What PCI devices are made of: configuration space, interrupts and DMA |
| `pci-*`, `pcie-*` | PCI Express hierarchy and links |
| `virtio-*` | Virtio devices, and a driver and conformance suite to test them |
| `vfio-*` | Passthrough by VFIO and vfio-user |
| `vtd` | Intel VT-d |
| `nvme-spec` | NVMe definitions |
| `metrics` | Counters, histograms and Prometheus's text format |
| `event`, `tap`, `unix-socket`, `guest-ram`, `disk-io`, `seccomp` | What Linux and macOS each do their own way: event primitives, tap interfaces, sockets, guest RAM, disk I/O, seccomp filters |
| `guest-agent`, `guest-client` | What runs programs and moves files in a guest for the host, over vsock, and the host's side of it |
| `e2e-*` | What the end-to-end tests run in a guest, and its output's format |

A crate's suffix is its role: `-spec` has a standard's definitions, `-device` a
device the guest sees, and `-testing` what drives one in tests.

Beside them are [`fuzz/`](fuzz), the fuzz targets, and [`xtask/`](xtask) and
[`tools/`](tools): `cargo xtask`, which builds images and runs the end-to-end
tests, and its scripts.

## Contributing

Contributions are welcome. Please read [CONTRIBUTING.md](CONTRIBUTING.md)
before you open a pull request.

## License

omega-vmm is licensed under the [Apache License 2.0](LICENSE).
