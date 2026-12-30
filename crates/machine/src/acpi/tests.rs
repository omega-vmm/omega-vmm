//! All that `write` writes, table by table, for VMs that between them have
//! everything it can: `golden/acpi-*.txt`. Every input is here.

use super::*;
use crate::golden::{check, hex};
use crate::{Aarch64, Parts, Topology as _, X86_64};
use std::fmt::Write;
use std::sync::Arc;
use vm_device::bus::{MmioAddress, MmioAddressOffset, PioAddress, PioAddressOffset};
use vm_device::{DeviceMmio, DevicePio};
use vm_memory::Bytes;

/// As `mmio64` has it for 46 bits of physical address.
const MMIO64: Range<u64> = 0x400_0000_0000..0x800_0000_0000;
const GIB: u64 = 1 << 30;

/// Two nodes of 2 GiB, the second in two pieces and on a host bridge of its
/// own, and a third of memory alone.
fn numa([a, b, c, d]: [Range<u64>; 4]) -> [Node; 3] {
    let node = |cpus: &[u8], memory, distances: [u8; 3]| Node {
        cpus: cpus.to_vec(),
        memory,
        hotplug: None,
        distances: distances.to_vec(),
    };
    [
        node(&[0, 1], vec![a], [10, 20, 30]),
        node(&[2, 3], vec![b, c], [21, 10, 31]),
        node(&[], vec![d], [40, 41, 10]),
    ]
}

/// A VM to be written of, with its name in the golden.
type Case<A> = (&'static str, Machine<A>, Boot<A>);

/// A VM of `cpus`, and no more than each has.
fn plain<A: Arch>(name: &'static str, cpus: &str, firmware: A::Firmware) -> Case<A> {
    let topology = A::Topology::new(cpus.parse().unwrap()).unwrap();
    let parts = Parts {
        serial: None,
        pci: Arc::new(Nothing),
        vtd: None,
        stop: crate::Stop::new(|_| ()),
    };
    let boot = Boot {
        host_bridges: vec![(0, 0..=255)],
        iommu: None,
        firmware,
    };
    let machine = Machine::new(topology, Vec::new(), MMIO64, parts);
    (name, machine, boot)
}

/// `case` with NUMA nodes, the second with a host bridge of its own.
fn with_numa<A: Arch>((name, mut machine, mut boot): Case<A>, numa: [Node; 3]) -> Case<A> {
    machine.numa = numa.into();
    boot.host_bridges = vec![(0, 0..=63), (1, 64..=255)];
    (name, machine, boot)
}

/// `case`, of one CPU, with memory at `ram` and more that may be plugged in.
fn with_hotplug<A: Arch>((name, mut machine, boot): Case<A>, ram: Range<u64>) -> Case<A> {
    machine.numa = vec![Node {
        cpus: vec![0],
        memory: vec![ram],
        hotplug: Some(4 * GIB..12 * GIB),
        distances: vec![10],
    }];
    (name, machine, boot)
}

fn with_iommu<A: Arch>((name, machine, mut boot): Case<A>, iommu: Iommu) -> Case<A> {
    boot.iommu = Some(iommu);
    (name, machine, boot)
}

/// Stands in for the PCI Express hierarchy, which no one reads.
struct Nothing;

impl DeviceMmio for Nothing {
    fn mmio_read(&self, _: MmioAddress, _: MmioAddressOffset, _: &mut [u8]) {}
    fn mmio_write(&self, _: MmioAddress, _: MmioAddressOffset, _: &[u8]) {}
}

impl DevicePio for Nothing {
    fn pio_read(&self, _: PioAddress, _: PioAddressOffset, _: &mut [u8]) {}
    fn pio_write(&self, _: PioAddress, _: PioAddressOffset, _: &[u8]) {}
}

/// The virtio-iommu at 00:03.0, for what is below two root ports.
fn virtio_iommu() -> Iommu {
    Iommu::Virtio(Bdf::new(0, 3, 0), vec![1..=16, 33..=48])
}

#[test]
fn x86_64() {
    use crate::x86_64::Firmware;

    let plain = |name, cpus| plain::<X86_64>(name, cpus, Firmware);
    let at = |start: u64, end: u64| start * GIB..end * GIB;
    let numa = numa([at(0, 2), at(2, 3), at(4, 5), at(5, 6)]);
    let vtd = Iommu::Intel(0xfed9_0000, vec![Bdf::new(0, 1, 0), Bdf::new(64, 2, 0)]);
    let vms = [
        plain("one CPU", "1"),
        plain("topology", "sockets=2,dies=2,cores=3,threads=2"),
        with_numa(plain("NUMA", "sockets=2,cores=2"), numa),
        with_iommu(plain("virtio-iommu", "1"), virtio_iommu()),
        with_iommu(plain("VT-d", "1"), vtd),
        with_hotplug(plain("memory hot-plug", "1"), 0..GIB),
    ];
    check(include_str!("../golden/acpi-x86_64.txt"), &tables(vms));
}

#[test]
fn aarch64() {
    use crate::aarch64::{Conduit, Firmware};

    let with = |name, cpus, conduit, unified_l1| {
        let firmware = Firmware {
            conduit,
            unified_l1,
        };
        plain::<Aarch64>(name, cpus, firmware)
    };
    let plain = |name, cpus| with(name, cpus, Conduit::Hvc, false);
    let at = |start: u64, end: u64| start * GIB..end * GIB;
    let numa = numa([at(2, 4), at(4, 5), at(5, 6), at(6, 7)]);
    let vms = [
        plain("one CPU", "1"),
        plain("topology", "sockets=2,cores=2,threads=2"),
        with("SMC", "1", Conduit::Smc, false),
        with("one L1", "1", Conduit::Hvc, true),
        with_numa(plain("NUMA", "sockets=2,cores=2"), numa),
        with_iommu(plain("virtio-iommu", "1"), virtio_iommu()),
        with_hotplug(plain("memory hot-plug", "1"), at(2, 3)),
    ];
    check(include_str!("../golden/acpi-aarch64.txt"), &tables(vms));
}

/// Each table of each of `vms`, found as a guest does; one that an earlier
/// VM has too is not repeated.
fn tables<A: Arch, const N: usize>(vms: [Case<A>; N]) -> Vec<(String, String)> {
    let mut seen: Vec<(Vec<u8>, String)> = Vec::new();
    let mut out = Vec::new();
    for (vm, machine, boot) in vms {
        for (at, table) in written(&machine, boot) {
            let kind = String::from_utf8(table[..4].to_vec()).unwrap();
            let kind = kind.replace("RSD ", "RSDP");
            let mut text = format!("at {at:#x}, {} bytes\n", table.len());
            if let Some((_, earlier)) = seen.iter().find(|(t, _)| *t == table) {
                writeln!(text, "as for {earlier}").unwrap();
            } else {
                text.push_str(&hex(&table));
                seen.push((table, vm.to_owned()));
            }
            out.push((format!("{vm}: {kind}"), text));
        }
    }
    out
}

/// The tables written for `machine`, by address. Nothing else is written
/// to where they go.
fn written<A: Arch>(machine: &Machine<A>, boot: Boot<A>) -> Vec<(u64, Vec<u8>)> {
    let acpi = A::MAP.acpi;
    let len = (acpi.end - acpi.start) as usize;
    let mem = GuestMemoryMmap::<()>::from_ranges(&[(GuestAddress(acpi.start), len)]).unwrap();
    let rsdp = write(&mem, machine, boot).unwrap();
    let mut all = vec![0; len];
    mem.read_slice(&mut all, GuestAddress(acpi.start)).unwrap();

    let offset = |at: u64| (at - acpi.start) as usize;
    let number = |at: u64, len: usize| {
        let bytes = &all[offset(at)..][..len];
        bytes.iter().rev().fold(0, |n, b| n << 8 | u64::from(*b))
    };
    let table = |at: u64, len: u64| {
        let table = all[offset(at)..][..len as usize].to_vec();
        let sum = table.iter().fold(0_u8, |sum, b| sum.wrapping_add(*b));
        assert_eq!(sum, 0, "the checksum at {at:#x}");
        (at, table)
    };
    let sized = |at: u64| table(at, number(at + 4, 4));
    let xsdt = number(rsdp + 24, 8);
    let mut tables = vec![table(rsdp, number(rsdp + 20, 4)), sized(xsdt)];
    for entry in (xsdt + 36..xsdt + number(xsdt + 4, 4)).step_by(8) {
        let at = number(entry, 8);
        tables.push(sized(at));
        if number(at, 4) == u64::from(u32::from_le_bytes(*b"FACP")) {
            tables.push(sized(number(at + 140, 8)));
        }
    }
    tables.sort();

    let mut rest = all.clone();
    for (at, table) in &tables {
        rest[offset(*at)..][..table.len()].fill(0);
    }
    assert!(rest.iter().all(|b| *b == 0), "not all is in a table");
    tables
}

#[test]
fn tables_must_fit() {
    let acpi = X86_64::MAP.acpi;
    let len = (acpi.end - acpi.start) as usize;
    let mem = GuestMemoryMmap::from_ranges(&[(GuestAddress(acpi.start), len)]).unwrap();
    let mut tables = Tables {
        mem: &mem,
        map: &acpi,
        next: acpi.end - 16,
    };
    assert_eq!(tables.put(&[1; 16]).unwrap(), acpi.end - 16);
    let e = tables.put(&[1]).unwrap_err().to_string();
    assert_eq!(e, "ACPI tables overflow");
}
