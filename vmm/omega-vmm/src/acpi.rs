//! Hardware-reduced ACPI: one PCI Express host bridge with its ECAM, the
//! local APICs and IO-APIC, the sleep and reset registers, and the
//! virtio-iommu's place in the hierarchy.

use crate::layout::{
    ACPI, ECAM, IOAPIC, LAPIC, MMIO32, MMIO64, RESET, RESET_VALUE, S5, SLEEP_CONTROL, SLEEP_STATUS,
};
use acpi_tables::Aml;
use acpi_tables::aml::{self, AddressSpace, AddressSpaceCacheable};
use acpi_tables::fadt::{FADTBuilder, Flags};
use acpi_tables::gas::{AccessSize, AddressSpace as Space, GAS};
use acpi_tables::madt::{
    EnabledStatus, IoApic, LocalInterruptController, MADT, ProcessorLocalApic,
};
use acpi_tables::mcfg::MCFG;
use acpi_tables::rsdp::Rsdp;
use acpi_tables::sdt::Sdt;
use acpi_tables::viot::{PciDevice, PciRange, VIOT, VirtIoPciIommu};
use acpi_tables::xsdt::XSDT;
use anyhow::{Result, ensure};
use pcie_spec::Bdf;
use std::ops::RangeInclusive;
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

const OEM: [u8; 6] = *b"OMEGA ";
const TABLE: [u8; 8] = *b"OMEGAVMM";
const NO_VGA: u16 = 1 << 2;
const NO_CMOS_RTC: u16 = 1 << 5;

/// Writes the tables, with a VIOT for a virtio-iommu at `viot`'s address
/// that translates requests from its buses; returns the RSDP's address.
pub(crate) fn write(
    mem: &GuestMemoryMmap,
    cpus: u8,
    viot: Option<(Bdf, Vec<RangeInclusive<u8>>)>,
) -> Result<u64> {
    let mut tables = Tables {
        mem,
        next: ACPI.start,
    };
    let rsdp_at = tables.reserve(Rsdp::len());
    let dsdt = tables.put(dsdt().as_slice())?;

    let mut fadt = FADTBuilder::new(OEM, TABLE, 1)
        .flag(Flags::HwReducedAcpi)
        .flag(Flags::ResetRegSup)
        .dsdt_64(dsdt);
    fadt.iapc_boot_arch = (NO_VGA | NO_CMOS_RTC).into();
    fadt.reset_reg = io_register(RESET);
    fadt.reset_value = RESET_VALUE;
    fadt.sleep_control_reg = io_register(SLEEP_CONTROL);
    fadt.sleep_status_reg = io_register(SLEEP_STATUS);
    let fadt = tables.put(&bytes(&fadt.finalize()))?;

    let mut madt = MADT::new(
        OEM,
        TABLE,
        1,
        LocalInterruptController::Address(LAPIC as u32),
    );
    for id in 0..cpus {
        madt.add_structure(ProcessorLocalApic::new(id, id, EnabledStatus::Enabled));
    }
    madt.add_structure(IoApic::new(0, IOAPIC as u32, 0));
    let madt = tables.put(&bytes(&madt))?;

    let mut mcfg = MCFG::new(OEM, TABLE, 1);
    mcfg.add_ecam(ECAM.start, 0, 0, 255);
    let mcfg = tables.put(&bytes(&mcfg))?;

    let mut xsdt = XSDT::new(OEM, TABLE, 1);
    for t in [fadt, madt, mcfg] {
        xsdt.add_entry(t);
    }
    if let Some((iommu, buses)) = viot {
        xsdt.add_entry(tables.put(&bytes(&viot_table(iommu, buses)))?);
    }
    let xsdt = tables.put(&bytes(&xsdt))?;
    mem.write_slice(&bytes(&Rsdp::new(OEM, xsdt)), GuestAddress(rsdp_at))?;
    Ok(rsdp_at)
}

struct Tables<'a> {
    mem: &'a GuestMemoryMmap,
    next: u64,
}

impl Tables<'_> {
    const fn reserve(&mut self, len: usize) -> u64 {
        let at = self.next;
        self.next = (at + len as u64).next_multiple_of(16);
        at
    }

    fn put(&mut self, data: &[u8]) -> Result<u64> {
        let at = self.reserve(data.len());
        ensure!(self.next <= ACPI.end, "ACPI tables overflow");
        self.mem.write_slice(data, GuestAddress(at))?;
        Ok(at)
    }
}

fn bytes(t: &dyn Aml) -> Vec<u8> {
    let mut v = Vec::new();
    t.to_aml_bytes(&mut v);
    v
}

/// Endpoint IDs are Requester IDs.
fn viot_table(iommu: Bdf, buses: Vec<RangeInclusive<u8>>) -> VIOT {
    let mut viot = VIOT::new(OEM, TABLE, 1);
    let pci = |b: Bdf| PciDevice::new(0, b.bus, b.dev(), b.func());
    let handle = viot.add_virtio_pci_iommu(VirtIoPciIommu::new(pci(iommu)));
    for b in buses {
        let (first, last) = (Bdf::new(*b.start(), 0, 0), Bdf::new(*b.end(), 31, 7));
        viot.add_pci_range(PciRange::new(pci(first), pci(last), &handle));
    }
    viot
}

fn io_register(port: u16) -> GAS {
    GAS::new(Space::SystemIo, 8, 0, AccessSize::ByteAccess, port.into())
}

fn dsdt() -> Sdt {
    let mmio32 = AddressSpace::new_memory(
        AddressSpaceCacheable::NotCacheable,
        true,
        MMIO32.start as u32,
        (MMIO32.end - 1) as u32,
        None,
    );
    let mmio64 = AddressSpace::new_memory(
        AddressSpaceCacheable::NotCacheable,
        true,
        MMIO64.start,
        MMIO64.end - 1,
        None,
    );
    let buses = AddressSpace::new_bus_number(0_u16, 255_u16);
    let cf8 = aml::IO::new(0xcf8, 0xcf8, 1, 8);
    let ecam = aml::Memory32Fixed::new(false, ECAM.start as u32, (ECAM.end - ECAM.start) as u32);
    let s5 = S5;

    let mut dsdt = Sdt::new(*b"DSDT", 36, 6, OEM, TABLE, 1);
    dsdt.append_slice(&bytes(&aml::Device::new(
        "_SB_.PCI0".into(),
        vec![
            &aml::Name::new("_HID".into(), &aml::EISAName::new("PNP0A08")),
            &aml::Name::new("_CID".into(), &aml::EISAName::new("PNP0A03")),
            &aml::Name::new("_UID".into(), &aml::ZERO),
            &aml::Name::new("_SEG".into(), &aml::ZERO),
            &aml::Name::new("_BBN".into(), &aml::ZERO),
            &aml::Name::new(
                "_CRS".into(),
                &aml::ResourceTemplate::new(vec![&buses, &cf8, &mmio32, &mmio64]),
            ),
            // The OS gets every control it asks for: native hot-plug, AER, PME.
            &aml::Method::new(
                "_OSC".into(),
                4,
                false,
                vec![&aml::Return::new(&aml::Arg(3))],
            ),
        ],
    )));
    dsdt.append_slice(&bytes(&aml::Device::new(
        "_SB_.MRES".into(),
        vec![
            &aml::Name::new("_HID".into(), &aml::EISAName::new("PNP0C02")),
            &aml::Name::new("_UID".into(), &aml::ONE),
            &aml::Name::new("_CRS".into(), &aml::ResourceTemplate::new(vec![&ecam])),
        ],
    )));
    dsdt.append_slice(&bytes(&aml::Name::new(
        "_S5_".into(),
        &aml::Package::new(vec![&s5, &s5]),
    )));
    dsdt
}
