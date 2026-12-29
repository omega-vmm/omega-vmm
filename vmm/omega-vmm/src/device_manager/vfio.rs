//! Devices over vfio-user, and the host's own bound to vfio-pci.

use anyhow::{Context, Result};
use vm_memory::GuestMemoryMmap;
use vmm_api::config::{self, Device};
use vmm_pci::{Irq, PciDevice};
use vmm_vfio::{Client, Host, Vfio, VfioDevice};

/// Why one cannot be plugged in, if the guest's memory is not shared.
pub(super) const NOT_MAPPED: &str = "it maps the guest's memory, which takes --shared-memory";

/// `v`, which `dev` is.
pub(super) fn over_socket(
    dev: &Device,
    v: &config::VfioUser,
    irq: &Irq,
    mem: &GuestMemoryMmap,
) -> Result<Box<dyn PciDevice>> {
    let pf = Box::new(Client::connect(&v.socket)?);
    let vfs = (v.vfs.iter())
        .map(|s| -> Result<Box<dyn Vfio>> { Ok(Box::new(Client::connect(s)?)) })
        .collect::<Result<_>>()?;
    let dev = VfioDevice::new(dev.to_string(), pf, vfs, irq, mem);
    Ok(Box::new(dev))
}

/// `v`, which `dev` is.
pub(super) fn on_host(
    dev: &Device,
    v: &config::Vfio,
    irq: &Irq,
    mem: &GuestMemoryMmap,
) -> Result<Box<dyn PciDevice>> {
    let f = Box::new(Host::open(&v.device).with_context(|| v.device.clone())?);
    let dev = VfioDevice::new(dev.to_string(), f, Vec::new(), irq, mem);
    Ok(Box::new(dev))
}
