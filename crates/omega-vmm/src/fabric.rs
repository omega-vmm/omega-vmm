//! The PCI Express hierarchy as it is while the VM runs: what the guest, the
//! REST API and the devices themselves reach it through.

use crate::device_factory::{DeviceFactory, Placement};
use anyhow::{anyhow, ensure};
use machine::acpi;
use metrics::Count;
use pci::{Access, Bdf, Doorbell, Doorbells};
use pci_fabric::Node;
use pci_fabric::port::{self, Port};
use pci_fabric::root::RootComplex;
use pci_fabric::routing::Routing;
use pcie_link_device::Event;
use std::collections::BTreeSet;
use std::fmt;
use std::ops::{Range, RangeInclusive};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::thread;
use virtio_device::Endpoints;
use vm_config::{State, Status};
use vm_device::bus::{MmioAddress, MmioAddressOffset, PioAddress, PioAddressOffset};
use vm_device::{DeviceMmio, DevicePio};
use vtd::RemappingUnit;

/// Why a port cannot be changed as asked.
#[derive(Debug)]
pub(crate) enum Error {
    NoPort(String),
    Empty(String),
    Invalid(anyhow::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoPort(id) => write!(f, "no port {id}"),
            Self::Empty(id) => write!(f, "{id} is empty"),
            Self::Invalid(e) => write!(f, "{e:#}"),
        }
    }
}

impl From<anyhow::Error> for Error {
    fn from(e: anyhow::Error) -> Self {
        Self::Invalid(e)
    }
}

/// What translates DMA from below the root ports with an IOMMU.
#[derive(Debug)]
enum Iommu {
    Virtio {
        at: Bdf,
        endpoints: Arc<Endpoints>,
    },
    /// With its registers' address.
    Intel(u64, Arc<RemappingUnit>),
}

/// The live PCI Express hierarchy, and what follows its configuration.
///
/// It claims PCI configuration I/O ports, ECAM and the device memory
/// windows. Each port keeps the configuration of what is in it.
#[derive(Debug)]
pub(crate) struct Fabric {
    root: Mutex<RootComplex<vm_config::Device>>,
    ecam: Range<u64>,
    /// The root buses' devices but for those the VMM adds itself, their
    /// ports empty: they stay as they were booted.
    booted: OnceLock<Vec<vm_config::Device>>,
    registry: Arc<dyn Doorbells>,
    /// The doorbells the hypervisor signals: those the root complex can
    /// reach as configuration last left it.
    doorbells: Mutex<Vec<Doorbell>>,
    /// The IOMMU, if a root port has one.
    iommu: OnceLock<Iommu>,
    /// How requests from the devices on links route, for their links.
    routing: Arc<RwLock<Routing>>,
}

impl Fabric {
    /// Bus 0 alone, with ECAM at `ecam`; has the hypervisor signal the
    /// doorbells it can, by `registry`.
    pub(crate) fn new(ecam: Range<u64>, registry: Arc<dyn Doorbells>) -> Arc<Self> {
        Arc::new(Self {
            root: Mutex::new(RootComplex::new(ecam.clone())),
            ecam,
            booted: OnceLock::new(),
            registry,
            doorbells: Mutex::default(),
            iommu: OnceLock::new(),
            routing: Arc::default(),
        })
    }

    pub(crate) const fn routing(&self) -> &Arc<RwLock<Routing>> {
        &self.routing
    }

    /// Starts a thread that acts on what devices on links send to what this
    /// returns: it empties the slots of those that are gone, and has ports
    /// log and route their errors.
    pub(crate) fn watch_links(self: &Arc<Self>) -> Sender<Event> {
        let (events, rx) = mpsc::channel();
        let fabric = Arc::downgrade(self);
        thread::spawn(move || {
            while let Ok(event) = rx.recv() {
                if let Some(fabric) = fabric.upgrade() {
                    fabric.link_event(event);
                }
            }
        });
        events
    }

    fn link_event(&self, event: Event) {
        match event {
            Event::Gone => self.detect_removals(),
            Event::AcsViolation(v) => {
                self.port_error(&v.port, |port| port.acs_violation(v.header, v.completed));
            }
            Event::Poisoned { port, header } => {
                self.port_error(&port, |port| port.poisoned(header));
            }
            Event::Error => self.root.lock().unwrap().route_errors(),
        }
    }

    fn detect_removals(&self) {
        let mut root = self.root.lock().unwrap();
        for status in root.ports() {
            if let Some(port) = root.port_mut(&status.id) {
                port.detect_removal();
            }
        }
        root.route_errors();
        self.sync(&root);
    }

    /// Has port `id` log an error, and routes the message it sends; None if
    /// there is no such port.
    pub(crate) fn port_error<R>(
        &self,
        id: &str,
        log: impl FnOnce(&mut Port<vm_config::Device>) -> R,
    ) -> Option<R> {
        let mut root = self.root.lock().unwrap();
        let logged = log(root.port_mut(id)?);
        root.route_errors();
        Some(logged)
    }

    /// Changes what is in port `id`; None if there is no such port.
    pub(crate) fn change_port<R>(
        &self,
        id: &str,
        change: impl FnOnce(&mut Port<vm_config::Device>) -> R,
    ) -> Option<R> {
        let mut root = self.root.lock().unwrap();
        let changed = change(root.port_mut(id)?);
        self.sync(&root);
        Some(changed)
    }

    /// Puts a device the VMM makes itself in the next slot of bus 0.
    pub(crate) fn add(&self, device: Node<vm_config::Device>) -> anyhow::Result<()> {
        self.root.lock().unwrap().add(0, device)?;
        Ok(())
    }

    /// The IOMMU as ACPI describes it.
    pub(crate) fn iommu(&self) -> Option<acpi::Iommu> {
        let root = self.root.lock().unwrap();
        Some(match self.iommu.get()? {
            &Iommu::Virtio { at, .. } => acpi::Iommu::Virtio(at, root.iommu_buses()),
            Iommu::Intel(at, _) => acpi::Iommu::Intel(*at, root.iommu_ports()),
        })
    }

    /// The VT-d remapping unit, if it is the IOMMU.
    pub(crate) fn remapping_unit(&self) -> Option<Arc<RemappingUnit>> {
        match self.iommu.get()? {
            Iommu::Intel(_, unit) => Some(Arc::clone(unit)),
            Iommu::Virtio { .. } => None,
        }
    }

    /// Tells the hypervisor, the IOMMU and the links what `root` now
    /// reaches.
    fn sync(&self, root: &RootComplex<vm_config::Device>) {
        self.sync_doorbells(root.doorbells());
        *self.routing.write().unwrap() = root.routing();
        match self.iommu.get() {
            Some(Iommu::Virtio { endpoints, .. }) => endpoints.sync(root.translated()),
            Some(Iommu::Intel(_, unit)) => unit.sync(root.translated()),
            None => {}
        }
    }

    /// Has the hypervisor signal the doorbells `now`, and no others.
    fn sync_doorbells(&self, now: Vec<Doorbell>) {
        let mut was = self.doorbells.lock().unwrap();
        for d in was.iter().filter(|d| !now.contains(d)) {
            self.registry.unregister(d);
        }
        for d in now.iter().filter(|d| !was.contains(d)) {
            self.registry.register(d);
        }
        *was = now;
    }

    /// Each host bridge's NUMA node and buses, once booted.
    pub(crate) fn host_bridges(&self) -> Vec<(u8, RangeInclusive<u8>)> {
        self.root.lock().unwrap().host_bridges()
    }

    /// Adds the root buses' devices, of `factory`'s making: a root port on
    /// NUMA node n > 0 to that node's own host bridge, the rest to bus 0,
    /// and `iommu` if a root port has one: a virtio-iommu after them. Then
    /// numbers the buses as firmware would.
    pub(crate) fn boot(
        &self,
        factory: &DeviceFactory,
        mut pci: Vec<vm_config::Device>,
        iommu: vm_config::Iommu,
    ) -> anyhow::Result<()> {
        pci.iter_mut().for_each(vm_config::Device::give_macs);
        self.check_ids(&pci, None)?;
        let built = pci
            .iter()
            .map(|dev| factory.build(dev, Placement::RootBus))
            .collect::<anyhow::Result<Vec<_>>>()?;
        let mut root = self.root.lock().unwrap();
        let mut translated = false;
        for (dev, built) in pci.iter().zip(built) {
            let mut numa = 0;
            if let vm_config::Device::RootPort(rp) = dev {
                numa = rp.numa;
                translated |= rp.iommu;
            }
            root.add(numa, built)?;
        }
        if translated {
            let iommu = match iommu {
                vm_config::Iommu::Virtio => {
                    let (device, endpoints) = factory.virtio_iommu()?;
                    let at = Bdf::new(0, root.add(0, device)?, 0);
                    Iommu::Virtio { at, endpoints }
                }
                vm_config::Iommu::Intel => {
                    let (at, unit) = factory.remapping_unit()?;
                    Iommu::Intel(at, unit)
                }
            };
            self.iommu
                .set(iommu)
                .map_err(|_| anyhow!("the devices boot once"))?;
        }
        root.number_buses()?;
        self.sync(&root);
        let booted = pci.iter().map(vm_config::Device::with_empty_ports);
        self.booted
            .set(booted.collect())
            .map_err(|_| anyhow!("the devices boot once"))
    }

    /// Resets every device in place, and numbers the buses again.
    pub(crate) fn reset(&self) -> anyhow::Result<()> {
        let mut root = self.root.lock().unwrap();
        root.reset();
        // The devices' doorbells and DMA end before the IOMMU lets go.
        self.sync(&root);
        if let Some(unit) = self.remapping_unit() {
            unit.reset();
        }
        root.number_buses()?;
        self.sync(&root);
        Ok(())
    }

    /// A configuration write can change what the bridges forward.
    fn access(&self, config_write: bool, f: impl FnOnce(&mut RootComplex<vm_config::Device>)) {
        let mut root = self.root.lock().unwrap();
        f(&mut root);
        if config_write {
            self.sync(&root);
        }
    }

    /// Removes every device, as each may have a socket to remove or requests
    /// in flight; a vCPU that still runs finds none.
    pub(crate) fn remove_devices(&self) {
        *self.root.lock().unwrap() = RootComplex::new(self.ecam.clone());
    }

    /// The root buses' devices, with what is now in each port.
    pub(crate) fn config(&self) -> Vec<vm_config::Device> {
        let root = self.root.lock().unwrap();
        let booted = self.booted.get().into_iter().flatten();
        booted.map(|dev| with_ports(&root, dev)).collect()
    }

    /// What the devices have counted.
    pub(crate) fn counts(&self) -> Vec<Count> {
        self.root.lock().unwrap().counts()
    }

    pub(crate) fn ports(&self) -> Vec<Status> {
        let root = self.root.lock().unwrap();
        let ports = root.ports().into_iter();
        ports.map(|port| status(&root, port)).collect()
    }

    pub(crate) fn port(&self, id: &str) -> Result<Status, Error> {
        let port = self.ports().into_iter().find(|p| p.id == id);
        port.ok_or_else(|| Error::NoPort(id.into()))
    }

    pub(crate) fn device(&self, id: &str) -> Result<vm_config::Device, Error> {
        let device = self.port(id)?.device;
        device.ok_or_else(|| Error::Empty(id.into()))
    }

    /// Checks that `devices` add no port of an ID there is, but those of
    /// `replacing`, which they take the place of.
    pub(crate) fn check_ids(
        &self,
        devices: &[vm_config::Device],
        replacing: Option<&vm_config::Device>,
    ) -> anyhow::Result<()> {
        let mut ids: BTreeSet<String> = self.ports().into_iter().map(|p| p.id).collect();
        for id in replacing.into_iter().flat_map(vm_config::Device::port_ids) {
            ids.remove(&id);
        }
        for id in devices.iter().flat_map(vm_config::Device::port_ids) {
            ensure!(ids.insert(id.clone()), "two ports are {id}");
        }
        Ok(())
    }
}

/// `dev`, with what is in each port of `root` at or below it.
fn with_ports(root: &RootComplex<vm_config::Device>, dev: &vm_config::Device) -> vm_config::Device {
    let mut dev = dev.clone();
    for (id, below) in dev.ports_mut() {
        *below = (root.port(&id).and_then(Port::config)).map(|d| Box::new(with_ports(root, d)));
    }
    dev
}

/// `port` of `root`, as the REST API gives it.
fn status(root: &RootComplex<vm_config::Device>, port: port::Status) -> Status {
    Status {
        address: port.address.map(|a| format!("0000:{a}")),
        slot: port.slot,
        buses: port.buses.map(|b| [*b.start(), *b.end()]),
        state: match port.state {
            port::State::Empty => State::Empty,
            port::State::On => State::On,
            port::State::Off => State::Off,
            port::State::Ejecting => State::Ejecting,
        },
        device: (root.port(&port.id).and_then(Port::config)).map(|d| with_ports(root, d)),
        id: port.id,
    }
}

impl DeviceMmio for Fabric {
    fn mmio_read(&self, base: MmioAddress, offset: MmioAddressOffset, data: &mut [u8]) {
        let addr = base.0 + offset;
        self.access(false, |root| root.mmio(addr, Access::Read(data)));
    }

    fn mmio_write(&self, base: MmioAddress, offset: MmioAddressOffset, data: &[u8]) {
        let addr = base.0 + offset;
        let config_write = self.ecam.contains(&addr);
        self.access(config_write, |root| root.mmio(addr, Access::Write(data)));
    }
}

/// `CONFIG_ADDRESS`, and then `CONFIG_DATA`.
impl DevicePio for Fabric {
    fn pio_read(&self, base: PioAddress, offset: PioAddressOffset, data: &mut [u8]) {
        let port = base.0 + offset;
        self.access(false, |root| root.pio(port, Access::Read(data)));
    }

    fn pio_write(&self, base: PioAddress, offset: PioAddressOffset, data: &[u8]) {
        let port = base.0 + offset;
        let config_write = offset >= 4;
        self.access(config_write, |root| root.pio(port, Access::Write(data)));
    }
}
