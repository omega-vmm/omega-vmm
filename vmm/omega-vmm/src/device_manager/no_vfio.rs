//! Devices over vfio-user and VFIO, which only Linux has.

use anyhow::{Result, bail};
use vm_memory::GuestMemoryMmap;
use vmm_api::config::{self, Device};
use vmm_pci::{Irq, PciDevice};

/// Why one cannot be plugged in.
pub(super) const NOT_MAPPED: &str = "vfio-user and VFIO devices need Linux";

pub(super) fn over_socket(
    dev: &Device,
    _: &config::VfioUser,
    _: &Irq,
    _: &GuestMemoryMmap,
) -> Result<Box<dyn PciDevice>> {
    bail!("{dev}: {NOT_MAPPED}")
}

pub(super) fn on_host(
    dev: &Device,
    _: &config::Vfio,
    _: &Irq,
    _: &GuestMemoryMmap,
) -> Result<Box<dyn PciDevice>> {
    bail!("{dev}: {NOT_MAPPED}")
}
