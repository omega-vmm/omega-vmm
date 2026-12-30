# Platform support

A guest always has the architecture of its host. An option that the host
cannot support is refused with an error, never silently ignored.

| | Linux, x86-64 | Linux, arm64 | macOS, Apple silicon |
| --- | --- | --- | --- |
| Hypervisor | KVM | KVM | Hypervisor.framework |
| PCI Express and hot-plug | Yes | Yes | Yes |
| virtio-blk | Yes | Yes | Regular files only |
| virtio-net | Tap or socket | Tap or socket | Socket |
| virtio-vsock, virtio-console, virtio-rng | Yes | Yes | Yes |
| Memory hot-plug | Yes | Yes | Yes |
| virtio-fs | Yes | Yes | No |
| IOMMU | virtio-iommu, VT-d | virtio-iommu | virtio-iommu |
| VFIO, vfio-user | Yes | Yes | No |
| CPU dies | Yes | No | No |
| Nested virtualization | Yes | Untested | M3 or later |
| seccomp sandbox | Yes | Yes | No |

Intel Macs are not supported.

## Linux on arm64

The host needs a GICv3 interrupt controller.

Nested virtualization needs Linux 6.16 or later, booted with
`kvm-arm.mode=nested`, and a CPU with FEAT_NV2. It is off unless you pass
`--nested on`. It has not yet been tested on such a host.

On some hosts KVM hides the L1 data cache from guests. Linux then shows no L3
cache in sysfs, but still balances load across each socket.

## macOS

macOS 15 or later is required. `cargo xtask vmm` signs the binary with the
`com.apple.security.hypervisor` entitlement, without which macOS does not let
it create a VM. If you build with `cargo build`, sign it yourself:

```sh
codesign --sign - --force \
    --entitlements crates/omega-vmm/omega-vmm.entitlements \
    target/release/omega-vmm
```

macOS has no equivalent of seccomp, so omega-vmm is not sandboxed there.

Nested virtualization is off unless you pass `--nested on`. Use it only with
guests you trust: a guest kernel can make Hypervisor.framework abort the
omega-vmm process, which stops the VM.

## Testing

Continuous integration boots guests on x86-64, and builds and unit-tests
arm64 Linux. macOS is tested by hand. See [testing](testing.md).
