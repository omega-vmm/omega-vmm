//! VT-d, which an arm64 machine has not.

use super::platform::NO_VTD;
use crate::acpi::{OEM, TABLE};
use acpi_tables::sdt::Sdt;
use anyhow::{Result, bail};
use std::sync::Arc;
use vm_memory::GuestMemoryMmap;
use vmm_pci::dma::Requester;
use vmm_pci::{Bdf, Irq};

/// There never is one: `new` fails.
#[derive(Debug)]
pub(crate) struct Vtd(());

#[expect(clippy::unused_self, reason = "another architecture's is one")]
impl Vtd {
    pub(crate) fn new(_: GuestMemoryMmap, _: Irq, _: bool) -> Result<Self> {
        bail!(NO_VTD)
    }

    pub(crate) const fn reset(&self) {}

    pub(crate) fn sync(&self, _: Vec<(Bdf, Arc<Requester>)>) {}

    pub(crate) fn dmar(&self, _: &[Bdf]) -> Sdt {
        Sdt::new(*b"DMAR", 48, 1, OEM, TABLE, 1)
    }
}
