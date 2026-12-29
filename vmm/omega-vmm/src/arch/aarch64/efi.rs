//! What UEFI firmware leaves a kernel, once its boot services have ended:
//! the system table, which finds ACPI's tables, and the memory map. Linux
//! takes ACPI and RAM from nowhere else on arm64.

use super::layout::{EFI, FIRMWARE};
use anyhow::{Result, ensure};
use flate2::Crc;
use std::ops::Range;
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

const PAGE: u64 = 0x1000;
/// `EFI_MEMORY_DESCRIPTOR`: its length, version, two of its types, and the
/// attribute of write-back memory.
pub(super) const DESCRIPTOR: u32 = 40;
pub(super) const DESCRIPTOR_VERSION: u32 = 1;
const CONVENTIONAL: u32 = 7;
const ACPI_RECLAIM: u32 = 9;
const WRITE_BACK: u64 = 1 << 3;

/// "IBI SYST", and version 2.8, whose runtime services may be absent.
const SIGNATURE: u64 = 0x5453_5953_2049_4249;
const REVISION: u32 = 0x2_0050;
const SYSTEM_TABLE: usize = 120;
/// Of the system table's header, with its CRC-32 at `CRC`.
const CRC: usize = 16;
const ACPI_20_TABLE: [u8; 16] = guid(0x8868_e871, 0xe4f1, 0x11d3, 0xbc22_0080_c73c_8881);
const RT_PROPERTIES_TABLE: [u8; 16] = guid(0xeb66_918a, 0x7eef, 0x402a, 0x842e_931d_21c3_8ae9);

/// Where what the kernel is told of is.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Tables {
    pub system_table: u64,
    pub memory_map: Range<u64>,
}

const fn guid(a: u32, b: u16, c: u16, d: u64) -> [u8; 16] {
    let (a, b, c, d) = (
        a.to_le_bytes(),
        b.to_le_bytes(),
        c.to_le_bytes(),
        d.to_be_bytes(),
    );
    [
        a[0], a[1], a[2], a[3], b[0], b[1], c[0], c[1], d[0], d[1], d[2], d[3], d[4], d[5], d[6],
        d[7],
    ]
}

/// Writes the tables, for a guest with RAM at `ram` and ACPI's at `rsdp`.
pub(super) fn write(mem: &GuestMemoryMmap, ram: &[Range<u64>], rsdp: u64) -> Result<Tables> {
    let mut next = EFI.start;
    let mut put = |data: &[u8]| -> Result<Range<u64>> {
        let at = next..next + data.len() as u64;
        next = at.end.next_multiple_of(16);
        ensure!(at.end <= EFI.end, "EFI's tables overflow");
        mem.write_slice(data, GuestAddress(at.start))?;
        Ok(at)
    };
    let vendor: Vec<u8> = ("omega-vmm\0".encode_utf16())
        .flat_map(u16::to_le_bytes)
        .collect();
    let vendor = put(&vendor)?.start;
    // Version 1, length 8, and none of the runtime services: without this
    // table, Linux takes all of them to be there, and calls them.
    let rt_properties = put(&[1, 0, 8, 0, 0, 0, 0, 0])?.start;
    let mut configuration = Vec::new();
    for (guid, at) in [(ACPI_20_TABLE, rsdp), (RT_PROPERTIES_TABLE, rt_properties)] {
        configuration.extend(guid);
        configuration.extend(at.to_le_bytes());
    }
    let configuration = put(&configuration)?.start;
    let system_table = put(&system_table(vendor, configuration, 2))?.start;
    let memory_map = put(&memory_map(ram))?;
    Ok(Tables {
        system_table,
        memory_map,
    })
}

/// `EFI_SYSTEM_TABLE`, without consoles, or boot or runtime services.
fn system_table(vendor: u64, configuration: u64, entries: u64) -> [u8; SYSTEM_TABLE] {
    let mut table = [0; SYSTEM_TABLE];
    let mut set = |at: usize, value: &[u8]| table[at..at + value.len()].copy_from_slice(value);
    set(0, &SIGNATURE.to_le_bytes());
    set(8, &REVISION.to_le_bytes());
    set(12, &(SYSTEM_TABLE as u32).to_le_bytes());
    set(24, &vendor.to_le_bytes());
    set(32, &1_u32.to_le_bytes());
    set(104, &entries.to_le_bytes());
    set(112, &configuration.to_le_bytes());
    let mut crc = Crc::new();
    crc.update(&table);
    table[CRC..CRC + 4].copy_from_slice(&crc.sum().to_le_bytes());
    table
}

/// RAM, of which `FIRMWARE` is to stay as it is for as long as ACPI is used.
fn memory_map(ram: &[Range<u64>]) -> Vec<u8> {
    let mut map = Vec::new();
    let mut add = |kind: u32, at: Range<u64>| {
        if !at.is_empty() {
            map.extend(kind.to_le_bytes());
            map.extend([0; 4]);
            map.extend(at.start.to_le_bytes());
            map.extend(0_u64.to_le_bytes());
            map.extend(((at.end - at.start) / PAGE).to_le_bytes());
            map.extend(WRITE_BACK.to_le_bytes());
        }
    };
    add(ACPI_RECLAIM, FIRMWARE);
    for r in ram {
        add(CONVENTIONAL, r.start.max(FIRMWARE.end)..r.end);
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arch::layout::{self, RAM};
    use vm_memory::GuestMemoryBackend;

    fn u64_at(bytes: &[u8], at: usize) -> u64 {
        u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
    }

    #[test]
    fn the_system_table_finds_acpi() {
        let mem = GuestMemoryMmap::from_ranges(&[(GuestAddress(RAM), 4 << 20)]).unwrap();
        let tables = write(&mem, &layout::ram(4 << 20), 0x8002_0000).unwrap();
        let mut table = [0; SYSTEM_TABLE];
        (mem.read_slice(&mut table, GuestAddress(tables.system_table))).unwrap();
        assert_eq!(&table[..8], b"IBI SYST");
        assert_eq!(table[8..16], [80, 0, 2, 0, 120, 0, 0, 0]);
        let crc = u32::from_le_bytes(table[CRC..CRC + 4].try_into().unwrap());
        table[CRC..CRC + 4].fill(0);
        let mut expected = Crc::new();
        expected.update(&table);
        assert_eq!(crc, expected.sum());
        assert_eq!(u64_at(&table, 88), 0, "no runtime services");
        assert_eq!(u64_at(&table, 104), 2);
        let mut entries = [0; 48];
        (mem.read_slice(&mut entries, GuestAddress(u64_at(&table, 112)))).unwrap();
        let acpi = [
            0x71, 0xe8, 0x68, 0x88, 0xf1, 0xe4, 0xd3, 0x11, 0xbc, 0x22, 0, 0x80, 0xc7, 0x3c, 0x88,
            0x81,
        ];
        assert_eq!(entries[..16], acpi);
        assert_eq!(u64_at(&entries, 16), 0x8002_0000);
        let properties = GuestAddress(u64_at(&entries, 40));
        assert_eq!(mem.read_obj::<u64>(properties).unwrap(), 0x8_0001);
        assert!(mem.last_addr().0 > tables.memory_map.end);
        assert_eq!(tables.memory_map.end - tables.memory_map.start, 80);
    }

    #[test]
    fn the_memory_map_is_all_of_ram() {
        let descriptor = |map: &[u8], n: usize| {
            let d = &map[n * DESCRIPTOR as usize..][..DESCRIPTOR as usize];
            assert_eq!(u64_at(d, 32), WRITE_BACK);
            (u64_at(d, 0) as u32, u64_at(d, 8), u64_at(d, 24))
        };
        let map = memory_map(&layout::ram(1 << 30));
        assert_eq!(map.len(), 80);
        assert_eq!(descriptor(&map, 0), (ACPI_RECLAIM, RAM, 0x200));
        let rest = (CONVENTIONAL, RAM + 0x20_0000, (1 << 18) - 0x200);
        assert_eq!(descriptor(&map, 1), rest);
    }
}
