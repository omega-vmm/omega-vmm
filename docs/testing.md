# Testing

`cargo xtask check` runs the linters, the unit tests and the end-to-end tests.
Run it before you open a pull request. The end-to-end tests boot guests, so
they need `/dev/kvm` or an Apple silicon Mac. `cargo xtask help` lists every
task.

| Command | What it does |
| --- | --- |
| `cargo test` | Unit and conformance tests, without a VM |
| `cargo xtask e2e` | Boots guests to test topology, devices, metrics and reboots |
| `cargo xtask e2e hotplug` | Runs those of these tests with `hotplug` in their names |
| `cargo xtask e2e nested` | Runs guests inside a guest. On a Mac, this also tests arm64 KVM |
| `cargo xtask e2e p2p` | Has devices passed through to a guest's guest [reach each other](#peer-to-peer-dma), on arm64 |
| `cargo xtask e2e ubuntu` | Boots an Ubuntu cloud image |
| `cargo xtask fuzz` | Fuzzes what a guest or linked device controls, with cargo-fuzz |
| `cargo kani -p pci -p pci-spec -p pcie-link` | Checks proofs of the bit-level PCI Express code, with Kani |

## Tests that boot guests

They are `#[test]`s in
[`crates/omega-vmm/tests/e2e/`](../crates/omega-vmm/tests/e2e/main.rs). Each
boots a VM of its own, and looks at it with commands in the guest's shell:

```rust
let vm = Vm::boot("--root-port id=rp0");
vm.remote("plug rp0 --disk path=disk.img,serial=hot").unwrap();
vm.wait("grep -x hot /sys/block/*/serial");
assert_eq!(vm.sh("cat /sys/block/vda/size"), "2048");
vm.power_off();
```

Use `vm.wait` for what the guest does in its own time, never a sleep.

`cargo test` leaves them out. `cargo xtask e2e` builds what they need and
runs them; what follows it chooses among them, as after `cargo test --`.

On Linux those of virtio-fs run `/usr/libexec/virtiofsd`, of the package
`virtiofsd`, which Debian 13 and Ubuntu 24.04 have.

A test that fails prints what it did, then the guest's console with
omega-vmm's log, which is also in `build/e2e/`.

## Peer-to-peer DMA

`cargo xtask e2e p2p` needs an arm64 host that allows nesting, such as an M3
or later with macOS 15, and [ohm](https://github.com/omega-vmm/ohm)'s simulated
chips `nvme0` and `virtio_blk0`, built, in the directory `OHM_BIN` names. They
are on PCIe links of a guest, which passes them through with VFIO to a guest of
its own. There they reach the Controller Memory Buffer of an NVMe controller,
or must not: while its memory is off, once it is unplugged, or where the IOMMU
does not map it.

The guest between runs a newer kernel than the other tests', which exports BARs
as dma-bufs, and then the usual one, which does not.
