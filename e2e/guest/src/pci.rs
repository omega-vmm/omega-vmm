//! PCI functions, as sysfs has them.

use crate::sys::{attr, link, names, set_attr};
use anyhow::{Context, Result};
use pci_spec as spec;
use std::fs;
use std::path::{Path, PathBuf};
use virtio_spec::transport::{VENDOR_ID, device_id};

const DEVICES: &str = "/sys/bus/pci/devices";
const DRIVERS: &str = "/sys/bus/pci/drivers";

/// The function at `bdf`, such as 0000:01:00.0.
pub(crate) fn at(bdf: &str) -> PathBuf {
    Path::new(DEVICES).join(bdf)
}

pub(crate) fn bdf(dev: &Path) -> &str {
    dev.file_name().and_then(|n| n.to_str()).unwrap_or_default()
}

/// The functions in `dir`, a bus's or a driver's, by address.
pub(crate) fn functions(dir: &Path) -> Vec<PathBuf> {
    let is_bdf = |n: &String| n.len() == "0000:00:00.0".len() && n.starts_with("0000:");
    let bdfs = names(dir).into_iter().filter(is_bdf);
    bdfs.map(|n| dir.join(n)).collect()
}

/// The functions `driver` is bound to.
pub(crate) fn bound(driver: &str) -> Vec<PathBuf> {
    functions(&Path::new(DRIVERS).join(driver))
}

/// The function with `vendor:device`, as sysfs spells them (0x1af4).
pub(crate) fn find(vendor: &str, device: &str) -> Result<PathBuf> {
    let matches = |d: &PathBuf| {
        attr(d, "vendor").is_ok_and(|v| v == vendor) && attr(d, "device").is_ok_and(|v| v == device)
    };
    let mut all = functions(Path::new(DEVICES)).into_iter();
    all.find(matches)
        .with_context(|| format!("no PCI device {vendor}:{device}"))
}

/// The virtio function of device type `device_type`, a `VIRTIO_ID_*`.
pub(crate) fn virtio(device_type: u32) -> Result<PathBuf> {
    find(
        &format!("{VENDOR_ID:#06x}"),
        &format!("{:#06x}", device_id(device_type)),
    )
}

pub(crate) fn driver(dev: &Path) -> String {
    link(dev, "driver").unwrap_or_default()
}

/// Hands `dev` to `driver`, or with `None` to whichever driver claims it.
pub(crate) fn rebind(dev: &Path, driver: Option<&str>) -> Result<()> {
    set_attr(dev, "driver_override", driver.unwrap_or("\n"))?;
    if let Some(old) = link(dev, "driver") {
        fs::write(Path::new(DRIVERS).join(old).join("unbind"), bdf(dev))?;
    }
    fs::write("/sys/bus/pci/drivers_probe", bdf(dev)).context("probe")
}

/// What a virtio device's driver made of `dev` in `class`, such as its
/// block device or network interface.
pub(crate) fn virtio_child(dev: &Path, class: &str) -> Option<String> {
    let virtio = names(dev).into_iter().find(|n| n.starts_with("virtio"))?;
    names(&dev.join(virtio).join(class)).into_iter().next()
}

/// Whether `dev`'s driver has Address Translation Services on: None if it
/// has no ATS capability.
pub(crate) fn ats(dev: &Path) -> Result<Option<bool>> {
    let config = fs::read(dev.join("config")).context("config space")?;
    let read = |reg| config_dw(&config, reg);
    let cap = spec::find_ext_cap(read, spec::EXT_CAP_ATS);
    Ok(cap.map(|at| read(at + spec::ats::CAP) & spec::ats::ENABLE != 0))
}

/// The DW at `reg` of configuration space `config`, 0 past its end.
pub(crate) fn config_dw(config: &[u8], reg: u16) -> u32 {
    let at = usize::from(reg);
    config
        .get(at..at + 4)
        .map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap()))
}
