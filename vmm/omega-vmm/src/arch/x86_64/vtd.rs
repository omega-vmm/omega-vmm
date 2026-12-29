//! The VT-d remapping unit: its registers, and how ACPI describes it.

use super::layout::VTD;
use crate::acpi::{OEM, TABLE};
use acpi_tables::sdt::Sdt;
use anyhow::Result;
use std::sync::Arc;
use vm_device::DeviceMmio;
use vm_device::bus::{MmioAddress, MmioAddressOffset};
use vm_memory::GuestMemoryMmap;
use vmm_pci::dma::Requester;
use vmm_pci::{Bdf, Irq};
use vmm_vtd::RemappingUnit;

#[derive(Debug)]
pub(crate) struct Vtd(RemappingUnit);

impl Vtd {
    /// With `caching` as `RemappingUnit::new` has it.
    #[expect(clippy::unnecessary_wraps, reason = "other architectures have none")]
    pub(crate) fn new(mem: GuestMemoryMmap, irq: Irq, caching: bool) -> Result<Self> {
        Ok(Self(RemappingUnit::new(mem, irq, caching)))
    }

    pub(crate) fn reset(&self) {
        self.0.reset();
    }

    pub(crate) fn sync(&self, now: Vec<(Bdf, Arc<Requester>)>) {
        self.0.sync(now);
    }

    /// The remapping unit for the devices below `ports`, which may use
    /// Address Translation Services.
    #[expect(clippy::unused_self, reason = "there is a table only for a unit")]
    pub(crate) fn dmar(&self, ports: &[Bdf]) -> Sdt {
        const HOST_ADDRESS_WIDTH: u8 = 48;
        const DRHD: u16 = 0;
        const ATSR: u16 = 2;
        const PCI_SUB_HIERARCHY: u8 = 2;
        let mut dmar = Sdt::new(*b"DMAR", 48, 1, OEM, TABLE, 1);
        dmar.write_u8(36, HOST_ADDRESS_WIDTH - 1);
        let scopes: Vec<u8> = (ports.iter())
            .flat_map(|p| [PCI_SUB_HIERARCHY, 8, 0, 0, 0, p.bus, p.dev(), p.func()])
            .collect();
        let mut drhd = Vec::new();
        drhd.extend(DRHD.to_le_bytes());
        drhd.extend((16 + scopes.len() as u16).to_le_bytes());
        drhd.extend([0, 0]);
        drhd.extend(0_u16.to_le_bytes());
        drhd.extend(VTD.start.to_le_bytes());
        drhd.extend(&scopes);
        dmar.append_slice(&drhd);
        let mut atsr = Vec::new();
        atsr.extend(ATSR.to_le_bytes());
        atsr.extend((8 + scopes.len() as u16).to_le_bytes());
        atsr.extend([0, 0]);
        atsr.extend(0_u16.to_le_bytes());
        atsr.extend(&scopes);
        dmar.append_slice(&atsr);
        dmar
    }
}

impl DeviceMmio for Vtd {
    fn mmio_read(&self, _: MmioAddress, offset: MmioAddressOffset, data: &mut [u8]) {
        self.0.read(offset, data);
    }

    fn mmio_write(&self, _: MmioAddress, offset: MmioAddressOffset, data: &[u8]) {
        self.0.write(offset, data);
    }
}
