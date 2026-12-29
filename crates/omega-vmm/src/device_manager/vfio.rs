//! Devices over vfio-user, and the host's own bound to vfio-pci.

use anyhow::{Context, Result};
use pci::MsiSender;
use pci_fabric::PciDevice;
use vfio_device::{Client, Host, Vfio, VfioDevice};
use vm_memory::GuestMemoryMmap;

/// `v`, which `dev` is.
pub(super) fn over_socket(
    dev: &vm_config::Device,
    v: &vm_config::VfioUser,
    msi_sender: &MsiSender,
    mem: &GuestMemoryMmap,
) -> Result<Box<dyn PciDevice>> {
    let pf = Box::new(Client::connect(&v.socket)?);
    let vfs = (v.vfs.iter())
        .map(|s| -> Result<Box<dyn Vfio>> { Ok(Box::new(Client::connect(s)?)) })
        .collect::<Result<_>>()?;
    let dev = VfioDevice::new(dev.to_string(), pf, vfs, msi_sender, mem);
    Ok(Box::new(dev))
}

/// `v`, which `dev` is.
pub(super) fn on_host(
    dev: &vm_config::Device,
    v: &vm_config::Vfio,
    msi_sender: &MsiSender,
    mem: &GuestMemoryMmap,
) -> Result<Box<dyn PciDevice>> {
    let f = Box::new(Host::open(&v.device).with_context(|| v.device.clone())?);
    let dev = VfioDevice::new(dev.to_string(), f, Vec::new(), msi_sender, mem);
    Ok(Box::new(dev))
}
