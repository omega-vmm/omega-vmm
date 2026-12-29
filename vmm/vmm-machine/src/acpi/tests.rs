//! All that `write` writes, table by table, for VMs that between them have
//! everything it can: `golden/acpi-*.txt`. Every input is here.

use super::*;
use crate::golden::{check, hex};
use crate::{Aarch64, Topology as _, X86_64};
use std::fmt::Write;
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
        distances: distances.to_vec(),
    };
    [
        node(&[0, 1], vec![a], [10, 20, 30]),
        node(&[2, 3], vec![b, c], [21, 10, 31]),
        node(&[], vec![d], [40, 41, 10]),
    ]
}

/// A VM of `cpus`, and no more than each has.
fn plain<A: Arch>(cpus: &str, firmware: A::Firmware) -> Platform<'static, A> {
    Platform {
        topology: A::Topology::new(cpus.parse().unwrap()).unwrap(),
        numa: &[],
        host_bridges: vec![(0, 0..=255)],
        mmio64: MMIO64,
        iommu: None,
        firmware,
    }
}

/// The virtio-iommu at 00:03.0, for what is below two root ports.
fn virtio_iommu() -> Iommu {
    Iommu::Virtio(Bdf::new(0, 3, 0), vec![1..=16, 33..=48])
}

#[test]
fn x86_64() {
    use crate::x86_64::Firmware;

    let at = |start: u64, end: u64| start * GIB..end * GIB;
    let numa = numa([at(0, 2), at(2, 3), at(4, 5), at(5, 6)]);
    let vms = [
        ("one CPU", plain("1", Firmware)),
        (
            "topology",
            plain("sockets=2,dies=2,cores=3,threads=2", Firmware),
        ),
        (
            "NUMA",
            Platform {
                numa: &numa,
                host_bridges: vec![(0, 0..=63), (1, 64..=255)],
                ..plain("sockets=2,cores=2", Firmware)
            },
        ),
        (
            "virtio-iommu",
            Platform {
                iommu: Some(virtio_iommu()),
                ..plain("1", Firmware)
            },
        ),
        (
            "VT-d",
            Platform {
                iommu: Some(Iommu::Intel(
                    0xfed9_0000,
                    vec![Bdf::new(0, 1, 0), Bdf::new(64, 2, 0)],
                )),
                ..plain("1", Firmware)
            },
        ),
    ];
    check(
        include_str!("../golden/acpi-x86_64.txt"),
        &tables::<X86_64, _>(vms),
    );
}

#[test]
fn aarch64() {
    use crate::aarch64::{Conduit, Firmware};

    let firmware = |conduit, unified_l1| Firmware {
        conduit,
        unified_l1,
    };
    let plain = |cpus| plain(cpus, firmware(Conduit::Hvc, false));
    let at = |start: u64, end: u64| start * GIB..end * GIB;
    let numa = numa([at(2, 4), at(4, 5), at(5, 6), at(6, 7)]);
    let vms = [
        ("one CPU", plain("1")),
        ("topology", plain("sockets=2,cores=2,threads=2")),
        (
            "SMC",
            Platform {
                firmware: firmware(Conduit::Smc, false),
                ..plain("1")
            },
        ),
        (
            "one L1",
            Platform {
                firmware: firmware(Conduit::Hvc, true),
                ..plain("1")
            },
        ),
        (
            "NUMA",
            Platform {
                numa: &numa,
                host_bridges: vec![(0, 0..=63), (1, 64..=255)],
                ..plain("sockets=2,cores=2")
            },
        ),
        (
            "virtio-iommu",
            Platform {
                iommu: Some(virtio_iommu()),
                ..plain("1")
            },
        ),
    ];
    check(
        include_str!("../golden/acpi-aarch64.txt"),
        &tables::<Aarch64, _>(vms),
    );
}

/// Each table of each of `vms`, found as a guest does; one that an earlier
/// VM has too is not repeated.
fn tables<A: Arch, const N: usize>(vms: [(&str, Platform<'_, A>); N]) -> Vec<(String, String)> {
    let mut seen: Vec<(Vec<u8>, String)> = Vec::new();
    let mut out = Vec::new();
    for (vm, platform) in vms {
        for (at, table) in written(platform) {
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

/// The tables written for `platform`, by address. Nothing else is written
/// to where they go.
fn written<A: Arch>(platform: Platform<'_, A>) -> Vec<(u64, Vec<u8>)> {
    let acpi = A::MAP.acpi;
    let len = (acpi.end - acpi.start) as usize;
    let mem = GuestMemoryMmap::<()>::from_ranges(&[(GuestAddress(acpi.start), len)]).unwrap();
    let rsdp = write(&mem, platform).unwrap();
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
