//! The platform's devices: where a guest reaches each, what interrupts it,
//! and how it learns so.

use crate::acpi;
use crate::serial::SerialDevice;
use crate::vtd::Vtd;
use crate::{Arch, StopReason};
use std::fmt;
use std::ops::Range;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use vm_device::{DeviceMmio, DevicePio};
use vtd::RemappingUnit;

/// A device outside the PCI Express hierarchy, or a range by which the
/// guest reaches that. The buses, what metrics call an access, and the DSDT
/// are all made of these.
#[derive(Debug)]
pub struct PlatformDevice {
    /// What metrics call it, by which devices may go together.
    pub name: &'static str,
    /// None for one with no registers.
    pub at: Option<Region>,
    pub irq: Option<u32>,
    /// Its part of the DSDT, given itself.
    pub aml: Option<fn(&Self) -> Vec<u8>>,
}

/// Where a device's registers are, and what answers there; None if nothing
/// does, though the guest is told of it.
pub enum Region {
    Mmio(Range<u64>, Option<OnMmio>),
    Ports(Range<u16>, Option<OnPorts>),
}

pub type OnMmio = Arc<dyn DeviceMmio + Send + Sync>;
pub type OnPorts = Arc<dyn DevicePio + Send + Sync>;

impl fmt::Debug for Region {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Mmio(range, _) => write!(f, "Mmio({range:#x?})"),
            Self::Ports(range, _) => write!(f, "Ports({range:#x?})"),
        }
    }
}

/// What a machine is put together of.
#[derive(Debug)]
pub struct Parts<P> {
    /// None if it goes nowhere.
    pub serial: Option<Arc<Mutex<SerialDevice>>>,
    /// The PCI Express hierarchy.
    pub pci: Arc<P>,
    pub vtd: Option<Arc<RemappingUnit>>,
    /// Told when the guest powers off or resets, where a device does that.
    pub exit: Sender<anyhow::Result<StopReason>>,
}

/// The devices of every machine, and those of `A`'s own, in the order that
/// the DSDT has them.
pub(crate) fn devices<A, P>(mmio64: &Range<u64>, parts: Parts<P>) -> Vec<PlatformDevice>
where
    A: Arch,
    P: DeviceMmio + DevicePio + Send + Sync + 'static,
{
    let map = A::MAP;
    let Parts {
        serial,
        pci,
        vtd,
        exit,
    } = parts;
    let mut devices = vec![
        PlatformDevice {
            aml: Some(acpi::ecam),
            ..pci_memory("pci_config", map.ecam, &pci)
        },
        pci_memory("pci_memory", map.mmio32, &pci),
        pci_memory("pci_memory", mmio64.clone(), &pci),
        PlatformDevice {
            name: "serial",
            at: Some(A::serial(serial)),
            irq: Some(map.serial_irq),
            aml: Some(acpi::serial),
        },
        PlatformDevice {
            name: "power_button",
            at: None,
            irq: Some(map.power_button_irq),
            aml: Some(acpi::power_button),
        },
    ];
    // The host bridges tell of these two, and the DMAR table of a unit.
    devices.extend(map.pci_config_io.map(|range| PlatformDevice {
        name: "pci_config",
        at: Some(Region::Ports(range, Some(pci))),
        irq: None,
        aml: None,
    }));
    devices.extend((map.vtd.zip(vtd)).map(|(range, unit)| PlatformDevice {
        name: "vtd",
        at: Some(Region::Mmio(range, Some(Arc::new(Vtd(unit))))),
        irq: None,
        aml: None,
    }));
    devices.extend(A::devices(exit));
    devices
}

fn pci_memory<P>(name: &'static str, range: Range<u64>, pci: &Arc<P>) -> PlatformDevice
where
    P: DeviceMmio + Send + Sync + 'static,
{
    PlatformDevice {
        name,
        at: Some(Region::Mmio(range, Some(Arc::<P>::clone(pci)))),
        irq: None,
        aml: None,
    }
}
