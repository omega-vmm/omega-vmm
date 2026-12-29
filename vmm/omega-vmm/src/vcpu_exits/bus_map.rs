//! Where a guest reaches each device, and what metrics call its exits.

use crate::device_manager::DeviceManager;
use crate::host::HERE;
use std::ops::RangeInclusive;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use vm_memory::{GuestAddress, GuestMemoryMmap};
use vmm_api::config::{self, Iommu, RootPort};
use vmm_machine::aarch64::msi_frame;
use vmm_machine::{
    Aarch64, Arch, Bus, Device, Labels, Line, Machine, Parts, Place, Region, SerialDevice,
    Topology as _, X86_64,
};
use vmm_pci::{IoEvents, recording_irq};
use vmm_seccomp::Seccomp;

const GIB: u64 = 1 << 30;

/// The devices of a VM with a serial port and `iommu`, but for the
/// hypervisor's own, and 46 bits of physical address.
fn devices<A: Arch>(iommu: Iommu) -> Vec<Device> {
    let mem = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x1000)]).unwrap();
    let (irq, io_events) = (recording_irq().0, IoEvents::new(|_, _| {}));
    let device_manager = DeviceManager::new(HERE, A::MAP, irq, mem, io_events, Seccomp::On, 1);
    let port = config::Device::RootPort(RootPort {
        id: "rp0".into(),
        iommu: true,
        numa: 0,
        device: None,
    });
    device_manager.boot(vec![port], iommu).unwrap();
    let parts = Parts {
        serial: Some(Arc::new(Mutex::new(serial()))),
        vtd: device_manager.remapping_unit(),
        pci: device_manager,
        exit: mpsc::channel().0,
    };
    let topology = A::Topology::new("1".parse().unwrap()).unwrap();
    let mmio64 = vmm_machine::mmio64(46);
    Machine::<A>::new(topology, Vec::new(), mmio64, parts).devices
}

fn serial() -> SerialDevice {
    SerialDevice::new(Line::new(|| ()), Box::new(std::io::sink())).unwrap()
}

fn names(bus: &Bus, place: Place) -> (&'static str, &'static str) {
    let Labels { reason, device } = bus.labels()[place.index()];
    (reason, device)
}

/// Every range of addresses that a device takes, with the labels its exits
/// have. The bus has no other: none with the first byte of a 64 KiB page or,
/// from 4 GiB to 16 TiB, of a GiB.
fn memory(devices: &[Device]) -> Vec<String> {
    let bus = Bus::new(devices).unwrap();
    let mut ranges: Vec<RangeInclusive<u64>> = (devices.iter())
        .filter_map(|d| match &d.at {
            Some(Region::Mmio(range, _)) => Some(range.start..=range.end - 1),
            Some(Region::Ports(..)) | None => None,
        })
        .collect();
    ranges.sort_by_key(|r| *r.start());
    let low = (0..4 * GIB).step_by(1 << 16);
    let high = (4 * GIB..16384 * GIB).step_by(1 << 30);
    for addr in low.chain(high) {
        let taken = ranges.iter().any(|r| r.contains(&addr));
        assert_eq!(bus.at(addr) != Place::NO_MEMORY, taken, "{addr:#x}");
    }
    let line = |range: RangeInclusive<u64>| {
        let (start, last) = range.into_inner();
        let place = bus.at(start);
        assert_eq!(place, bus.at(last), "one at {start:#x}");
        let (reason, name) = names(&bus, place);
        format!("{start:#x}..={last:#x} {reason} {name}")
    };
    ranges.into_iter().map(line).collect()
}

#[test]
fn x86_64() {
    let devices = [Iommu::Virtio, Iommu::Intel].map(devices::<X86_64>);
    let [bus, with_vtd] = devices.each_ref().map(|d| Bus::new(d).unwrap());
    // Read, which none of them minds.
    let ports: Vec<_> = (0..=u16::MAX)
        .map(|port| (port, bus.read_port(port, &mut [0])))
        .filter(|(_, place)| *place != Place::NO_PORT)
        .collect();
    let ports: Vec<_> = (ports.chunk_by(|a, b| a.0 + 1 == b.0 && a.1 == b.1))
        .map(|range| {
            let (start, place) = range[0];
            let last = range[range.len() - 1].0;
            let (reason, name) = names(&bus, place);
            format!("{start:#x}..={last:#x} {reason} {name}")
        })
        .collect();
    let expected = [
        "0x3f8..=0x3ff io serial",
        "0x600..=0x602 io acpi_shutdown",
        "0xcf8..=0xcff io pci_config",
    ];
    assert_eq!(ports, expected);
    assert_eq!(names(&bus, bus.read_port(0x80, &mut [0])), ("io", "none"));

    let expected = [
        "0xc0000000..=0xdfffffff mmio pci_memory",
        "0xe0000000..=0xefffffff mmio pci_config",
        "0xfed90000..=0xfed90fff mmio vtd",
        "0x40000000000..=0x7ffffffffff mmio pci_memory",
    ];
    assert_eq!(memory(&devices[1]), expected);
    let [pci, ecam, _, high] = expected;
    assert_eq!(memory(&devices[0]), [pci, ecam, high]);
    assert_eq!(names(&bus, bus.at(0xfed9_0000)), ("mmio", "none"));
    assert_eq!(names(&with_vtd, with_vtd.at(0xfed9_0000)), ("mmio", "vtd"));
}

#[test]
fn aarch64() {
    let mut devices = devices::<Aarch64>(Iommu::Virtio);
    let expected = [
        "0xc000000..=0xc000007 mmio serial",
        "0xc010000..=0xc01ffff mmio clock",
        "0x10000000..=0x6fffffff mmio pci_memory",
        "0x70000000..=0x7fffffff mmio pci_config",
        "0x40000000000..=0x7ffffffffff mmio pci_memory",
    ];
    assert_eq!(memory(&devices), expected);
    let bus = Bus::new(&devices).unwrap();
    assert_eq!(names(&bus, bus.at(0x0802_0000)), ("mmio", "none"));
    // KVM's stand-in for what is the hypervisor's own.
    devices.push(msi_frame(recording_irq().0));
    let with_frame = memory(&devices);
    assert_eq!(with_frame[0], "0x8020000..=0x802ffff mmio msi_frame");
    assert_eq!(with_frame[1..], expected);
}
