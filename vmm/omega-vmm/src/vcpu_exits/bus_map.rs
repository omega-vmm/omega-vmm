//! Where a guest reaches each device, and what metrics call its exits.

use super::Device;
use crate::device_manager::DeviceManager;
use crate::devices::line::Line;
use crate::devices::serial::SerialDevice;
use crate::hypervisor::Arch;
use crate::platform;
use std::ops::Range;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use vm_device::bus::MmioAddress;
use vm_device::device_manager::{IoManager, MmioManager};
use vm_memory::{GuestAddress, GuestMemoryMmap};
use vmm_api::config::{self, Iommu, RootPort};
use vmm_machine::Arch as _;
use vmm_pci::{IoEvents, recording_irq};
use vmm_seccomp::Seccomp;

const GIB: u64 = 1 << 30;
/// As `mmio64` has it for 46 bits of physical address.
const MMIO64: Range<u64> = 0x400_0000_0000..0x800_0000_0000;

/// The buses of a VM with a serial port and `iommu`, but for the
/// hypervisor's own devices.
fn buses(iommu: Iommu) -> IoManager {
    let mem = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x1000)]).unwrap();
    let (irq, io_events) = (recording_irq().0, IoEvents::new(|_, _| {}));
    let device_manager = DeviceManager::new(Arch::MAP, irq, mem, io_events, Seccomp::On, false, 1);
    let port = config::Device::RootPort(RootPort {
        id: "rp0".into(),
        iommu: true,
        numa: 0,
        device: None,
    });
    device_manager.boot(vec![port], iommu).unwrap();
    let mut io = IoManager::new();
    platform::register_serial(&mut io, Arc::new(Mutex::new(serial()))).unwrap();
    platform::register(&mut io, mpsc::channel().0).unwrap();
    platform::register_pci(&mut io, &device_manager, &MMIO64).unwrap();
    io
}

fn serial() -> SerialDevice {
    SerialDevice::new(Line::new(|| ()), Box::new(std::io::sink())).unwrap()
}

/// Every range of addresses that a device takes, with the labels its exits
/// have: those with the first byte of a 64 KiB page or, from 4 GiB to
/// 16 TiB, of a GiB.
fn memory(io: &IoManager) -> Vec<String> {
    let low = (0..4 * GIB).step_by(1 << 16);
    let high = (4 * GIB..16384 * GIB).step_by(1 << 30);
    let mut found: Vec<_> = (low.chain(high))
        .filter_map(|addr| io.mmio_device(MmioAddress(addr)))
        .map(|(range, _)| (range.base().0, range.last().0))
        .collect();
    found.dedup();
    let line = |(start, last)| {
        let device = Device::at_address(start, true);
        assert_eq!(device, Device::at_address(last, true), "one at {start:#x}");
        let (reason, name) = device.names();
        format!("{start:#x}..={last:#x} {reason} {name}")
    };
    found.into_iter().map(line).collect()
}

#[cfg(target_arch = "x86_64")]
#[test]
fn x86_64() {
    use vm_device::bus::PioAddress;
    use vm_device::device_manager::PioManager;

    let io = buses(Iommu::Virtio);
    let ports: Vec<_> = (0..=u16::MAX)
        .filter(|port| io.pio_device(PioAddress(*port)).is_some())
        .map(|port| (port, Device::at_port(port, true).names()))
        .collect();
    let ports: Vec<_> = (ports.chunk_by(|a, b| a.0 + 1 == b.0 && a.1 == b.1))
        .map(|range| {
            let (start, (reason, name)) = range[0];
            let last = range[range.len() - 1].0;
            format!("{start:#x}..={last:#x} {reason} {name}")
        })
        .collect();
    let expected = [
        "0x3f8..=0x3ff io serial",
        "0x600..=0x602 io acpi_shutdown",
        "0xcf8..=0xcff io pci_config",
    ];
    assert_eq!(ports, expected);
    assert_eq!(Device::at_port(0x80, false).names(), ("io", "none"));

    let expected = [
        "0xc0000000..=0xdfffffff mmio pci_memory",
        "0xe0000000..=0xefffffff mmio pci_config",
        "0xfed90000..=0xfed90fff mmio vtd",
        "0x40000000000..=0x7ffffffffff mmio pci_memory",
    ];
    assert_eq!(memory(&buses(Iommu::Intel)), expected);
    let [pci, ecam, _, high] = expected;
    assert_eq!(memory(&io), [pci, ecam, high]);
    let none = Device::at_address(0xfed9_0000, false);
    assert_eq!(none.names(), ("mmio", "none"));
}

#[cfg(target_arch = "aarch64")]
#[test]
fn aarch64() {
    let expected = [
        "0xc000000..=0xc000007 mmio serial",
        "0xc010000..=0xc01ffff mmio clock",
        "0x10000000..=0x6fffffff mmio pci_memory",
        "0x70000000..=0x7fffffff mmio pci_config",
        "0x40000000000..=0x7ffffffffff mmio pci_memory",
    ];
    assert_eq!(memory(&buses(Iommu::Virtio)), expected);
    // The hypervisor's own, or KVM's stand-in for it.
    let frame = Device::at_address(0x0802_0000, true);
    assert_eq!(frame, Device::at_address(0x0802_ffff, true));
    assert_eq!(frame.names(), ("mmio", "msi_frame"));
    let none = Device::at_address(0x0802_0000, false);
    assert_eq!(none.names(), ("mmio", "none"));
}
