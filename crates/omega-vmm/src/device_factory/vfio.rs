//! Devices over vfio-user, and the host's own bound to vfio-pci.

use anyhow::{Context, Result};
use pci::MsiSender;
use pci::dma::Ram;
use vfio_device::{Client, Host, Vfio, VfioDevice};

/// `v`, which `dev` is.
pub(super) fn over_socket(
    dev: &vm_config::Device,
    v: &vm_config::VfioUser,
    msi_sender: &MsiSender,
    mem: &Ram,
) -> Result<VfioDevice> {
    let pf = Box::new(Client::connect(&v.socket)?);
    let vfs = (v.vfs.iter())
        .map(|s| -> Result<Box<dyn Vfio>> { Ok(Box::new(Client::connect(s)?)) })
        .collect::<Result<_>>()?;
    Ok(VfioDevice::new(dev.to_string(), pf, vfs, msi_sender, mem)?)
}

/// `v`, which `dev` is.
pub(super) fn on_host(
    dev: &vm_config::Device,
    v: &vm_config::Vfio,
    msi_sender: &MsiSender,
    mem: &Ram,
) -> Result<VfioDevice> {
    let f = Box::new(Host::open(&v.device).with_context(|| v.device.clone())?);
    let vfs = Vec::new();
    Ok(VfioDevice::new(dev.to_string(), f, vfs, msi_sender, mem)?)
}
