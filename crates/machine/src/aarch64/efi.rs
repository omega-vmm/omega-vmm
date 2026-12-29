//! What UEFI firmware leaves a kernel, once its boot services have ended:
//! the system table, which finds ACPI's tables, the memory map, and the
//! runtime services. Linux takes ACPI, RAM and, with ACPI, the time from
//! nowhere else on arm64.
//!
//! Of the runtime services there is `GetTime`; the rest are unsupported.
//! They are where their virtual addresses are to be, as if the kernel's EFI
//! stub had called `SetVirtualAddressMap` with physical ones.

use super::layout::{CLOCK, EFI, EFI_RUNTIME, FIRMWARE};
use crate::{MachineError, Result};
use flate2::Crc;
use std::ops::Range;
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

const PAGE: u64 = 0x1000;
/// `EFI_MEMORY_DESCRIPTOR`: its length, version, types and attributes.
pub(super) const DESCRIPTOR: u32 = 40;
pub(super) const DESCRIPTOR_VERSION: u32 = 1;
const RUNTIME_CODE: u32 = 5;
const CONVENTIONAL: u32 = 7;
const ACPI_RECLAIM: u32 = 9;
const MMIO: u32 = 11;
const UNCACHEABLE: u64 = 1 << 0;
const WRITE_BACK: u64 = 1 << 3;
const READ_ONLY: u64 = 1 << 17;
/// The runtime services use it.
const RUNTIME: u64 = 1 << 63;

/// "IBI SYST" and "RUNTSERV", and version 2.8, whose runtime services may
/// be unsupported.
const SIGNATURE: u64 = 0x5453_5953_2049_4249;
const RUNTIME_SIGNATURE: u64 = 0x5652_4553_544e_5552;
const REVISION: u32 = 0x2_0050;
const SYSTEM_TABLE: usize = 120;
/// The table of 14 runtime services, `GetTime` first.
const RUNTIME_TABLE: usize = 24 + 14 * 8;
/// Of a table's header, its CRC-32.
const CRC: usize = 16;
const ACPI_20_TABLE: [u8; 16] = guid(0x8868_e871, 0xe4f1, 0x11d3, 0xbc22_0080_c73c_8881);
const RT_PROPERTIES_TABLE: [u8; 16] = guid(0xeb66_918a, 0x7eef, 0x402a, 0x842e_931d_21c3_8ae9);

/// `EFI_RT_PROPERTIES_TABLE`'s names for two services.
const GET_TIME: u8 = 1 << 0;
const SET_TIME: u8 = 1 << 1;

/// The services' code, which follows the table: `GetTime(time, capabilities)`,
/// and at `UNSUPPORTED` the rest.
const CODE: [u32; 20] = [
    0xd503_245f,                                   // bti c
    0xb400_0180,                                   // cbz x0, invalid
    0xd2a0_0002 | (CLOCK.start >> 16 << 5) as u32, // movz x2, #CLOCK
    0xf940_0042,                                   // ldr x2, [x2]
    0xd360_fc43,                                   // lsr x3, x2, #32
    0x2900_0c02,                                   // stp w2, w3, [x0]
    0x2901_7c1f,                                   // stp wzr, wzr, [x0, #8]
    0xb400_0081,                                   // cbz x1, 0f
    0x5280_0022,                                   // mov w2, #1: once a second
    0x2900_7c22,                                   // stp w2, wzr, [x1]
    0x3900_203f,                                   // strb wzr, [x1, #8]
    0xd280_0000,                                   // 0: mov x0, #0: EFI_SUCCESS
    0xd65f_03c0,                                   // ret
    0xd280_0040,                                   // invalid: mov x0, #2
    0xf2f0_0000,                                   // movk x0, #0x8000, lsl #48
    0xd65f_03c0,                                   // ret
    0xd503_245f,                                   // UNSUPPORTED: bti c
    0xd280_0060,                                   // mov x0, #3
    0xf2f0_0000,                                   // movk x0, #0x8000, lsl #48
    0xd65f_03c0,                                   // ret
];
const UNSUPPORTED: usize = 16;
const _: () = assert!(CLOCK.start.is_multiple_of(1 << 16) && CLOCK.start < 1 << 32);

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
        if at.end > EFI.end {
            return Err(MachineError::EfiOverflows);
        }
        mem.write_slice(data, GuestAddress(at.start))?;
        Ok(at)
    };
    let vendor: Vec<u8> = ("omega-vmm\0".encode_utf16())
        .flat_map(u16::to_le_bytes)
        .collect();
    let vendor = put(&vendor)?.start;
    // Version 1, length 8, and the services there are, or Linux would call
    // the others too. SetTime only returns EFI_UNSUPPORTED, but is named:
    // Linux 6.8 has rtc-efi, its clock, only if both of them are.
    let rt_properties = put(&[1, 0, 8, 0, GET_TIME | SET_TIME, 0, 0, 0])?.start;
    let mut configuration = Vec::new();
    for (guid, at) in [(ACPI_20_TABLE, rsdp), (RT_PROPERTIES_TABLE, rt_properties)] {
        configuration.extend(guid);
        configuration.extend(at.to_le_bytes());
    }
    let configuration = put(&configuration)?.start;
    let system_table = put(&system_table(vendor, configuration, 2))?.start;
    mem.write_slice(&runtime_services(), GuestAddress(EFI_RUNTIME.start))?;
    let memory_map = put(&memory_map(ram))?;
    Ok(Tables {
        system_table,
        memory_map,
    })
}

/// `EFI_SYSTEM_TABLE`, without consoles or boot services.
fn system_table(vendor: u64, configuration: u64, entries: u64) -> [u8; SYSTEM_TABLE] {
    let mut table = [0; SYSTEM_TABLE];
    let mut set = |at: usize, value: &[u8]| table[at..at + value.len()].copy_from_slice(value);
    set(0, &SIGNATURE.to_le_bytes());
    set(8, &REVISION.to_le_bytes());
    set(12, &(SYSTEM_TABLE as u32).to_le_bytes());
    set(24, &vendor.to_le_bytes());
    set(32, &1_u32.to_le_bytes());
    set(88, &EFI_RUNTIME.start.to_le_bytes());
    set(104, &entries.to_le_bytes());
    set(112, &configuration.to_le_bytes());
    checksum(&mut table);
    table
}

/// `EFI_RUNTIME_SERVICES`, then their code.
fn runtime_services() -> Vec<u8> {
    let mut table = vec![0; 24];
    table[..8].copy_from_slice(&RUNTIME_SIGNATURE.to_le_bytes());
    table[8..12].copy_from_slice(&REVISION.to_le_bytes());
    table[12..16].copy_from_slice(&(RUNTIME_TABLE as u32).to_le_bytes());
    let code = EFI_RUNTIME.start + RUNTIME_TABLE as u64;
    table.extend(code.to_le_bytes());
    while table.len() < RUNTIME_TABLE {
        table.extend((code + 4 * UNSUPPORTED as u64).to_le_bytes());
    }
    checksum(&mut table);
    table.extend(CODE.iter().flat_map(|i| i.to_le_bytes()));
    table
}

/// Gives a table, whose CRC-32 is zero yet, its own.
fn checksum(table: &mut [u8]) {
    let mut crc = Crc::new();
    crc.update(table);
    table[CRC..CRC + 4].copy_from_slice(&crc.sum().to_le_bytes());
}

/// RAM, of which `FIRMWARE` is to stay as it is for as long as ACPI is used,
/// and what the runtime services use.
fn memory_map(ram: &[Range<u64>]) -> Vec<u8> {
    let mut map = Vec::new();
    let mut add = |kind: u32, at: Range<u64>, attributes: u64| {
        if !at.is_empty() {
            map.extend(kind.to_le_bytes());
            map.extend([0; 4]);
            map.extend(at.start.to_le_bytes());
            let mapped = attributes & RUNTIME != 0;
            map.extend((if mapped { at.start } else { 0 }).to_le_bytes());
            map.extend(((at.end - at.start) / PAGE).to_le_bytes());
            map.extend(attributes.to_le_bytes());
        }
    };
    add(MMIO, CLOCK, UNCACHEABLE | RUNTIME);
    add(ACPI_RECLAIM, FIRMWARE.start..EFI_RUNTIME.start, WRITE_BACK);
    let code = WRITE_BACK | READ_ONLY | RUNTIME;
    add(RUNTIME_CODE, EFI_RUNTIME, code);
    add(ACPI_RECLAIM, EFI_RUNTIME.end..FIRMWARE.end, WRITE_BACK);
    for r in ram {
        add(CONVENTIONAL, r.start.max(FIRMWARE.end)..r.end, WRITE_BACK);
    }
    map
}

#[cfg(test)]
mod tests {
    use super::super::layout::{self, RAM};
    use super::*;
    use vm_memory::GuestMemoryBackend;

    fn u64_at(bytes: &[u8], at: usize) -> u64 {
        u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
    }

    #[test]
    fn the_system_table_finds_acpi() {
        let mem = GuestMemoryMmap::from_ranges(&[(GuestAddress(RAM), 4 << 20)]).unwrap();
        let tables = write(&mem, &layout::ram(4 << 20), 0x8003_0000).unwrap();
        let mut table = [0; SYSTEM_TABLE];
        (mem.read_slice(&mut table, GuestAddress(tables.system_table))).unwrap();
        assert_eq!(&table[..8], b"IBI SYST");
        assert_eq!(table[8..16], [80, 0, 2, 0, 120, 0, 0, 0]);
        let crc = u32::from_le_bytes(table[CRC..CRC + 4].try_into().unwrap());
        table[CRC..CRC + 4].fill(0);
        let mut expected = Crc::new();
        expected.update(&table);
        assert_eq!(crc, expected.sum());
        assert_eq!(u64_at(&table, 88), EFI_RUNTIME.start);
        assert_eq!(u64_at(&table, 104), 2);
        let mut entries = [0; 48];
        (mem.read_slice(&mut entries, GuestAddress(u64_at(&table, 112)))).unwrap();
        let acpi = [
            0x71, 0xe8, 0x68, 0x88, 0xf1, 0xe4, 0xd3, 0x11, 0xbc, 0x22, 0, 0x80, 0xc7, 0x3c, 0x88,
            0x81,
        ];
        assert_eq!(entries[..16], acpi);
        assert_eq!(u64_at(&entries, 16), 0x8003_0000);
        let properties = GuestAddress(u64_at(&entries, 40));
        assert_eq!(mem.read_obj::<u64>(properties).unwrap(), 0x3_0008_0001);
        assert!(mem.last_addr().0 > tables.memory_map.end);
        assert_eq!(tables.memory_map.end - tables.memory_map.start, 200);
    }

    #[test]
    fn get_time_is_the_one_runtime_service() {
        let services = runtime_services();
        assert_eq!(&services[..8], b"RUNTSERV");
        assert!(services.len() as u64 <= EFI_RUNTIME.end - EFI_RUNTIME.start);
        let at = |n: usize| (u64_at(&services, 24 + 8 * n) - EFI_RUNTIME.start) as usize;
        let bti = 0xd503_245f_u32.to_le_bytes();
        for n in 0..14 {
            assert_eq!(services[at(n)..at(n) + 4], bti, "service {n}");
            assert_eq!(at(n) == at(0), n == 0);
        }
        assert_eq!(at(0), RUNTIME_TABLE);
        // movz x2, #0xc01, lsl #16
        assert_eq!(CODE[2], 0xd2a1_8022);
    }

    #[test]
    fn the_memory_map_is_all_of_ram() {
        let descriptor = |map: &[u8], n: usize| {
            let d = &map[n * DESCRIPTOR as usize..][..DESCRIPTOR as usize];
            let (at, virt, attributes) = (u64_at(d, 8), u64_at(d, 16), u64_at(d, 32));
            let runtime = attributes & RUNTIME != 0;
            assert_eq!(virt, if runtime { at } else { 0 });
            (u64_at(d, 0) as u32, at, u64_at(d, 24), attributes)
        };
        let map = memory_map(&layout::ram(1 << 30));
        assert_eq!(map.len(), 200);
        let expected = [
            (MMIO, CLOCK.start, 0x10, 1 << 63 | 1),
            (ACPI_RECLAIM, RAM, 0x20, 8),
            (RUNTIME_CODE, RAM + 0x2_0000, 0x10, 1 << 63 | 1 << 17 | 8),
            (ACPI_RECLAIM, RAM + 0x3_0000, 0x1d0, 8),
            (CONVENTIONAL, RAM + 0x20_0000, (1 << 18) - 0x200, 8),
        ];
        for (n, expected) in expected.into_iter().enumerate() {
            assert_eq!(descriptor(&map, n), expected);
        }
    }
}
