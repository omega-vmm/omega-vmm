#[cfg(target_os = "linux")]
mod vfio;

use crate::host::Features;
use anyhow::{Context, anyhow, ensure};
use machine::{Map, acpi};
use metrics::Count;
use pci::config_space::PortType;
use pci::dma::mappings_max;
use pci::{Access, Bdf, Doorbell, Doorbells, MsiSender};
use pci_fabric::PciDevice;
use pci_fabric::port::{self, Port};
use pci_fabric::root::RootComplex;
use pci_fabric::routing::Routing;
use pci_fabric::switch::Switch;
use pcie_link_device::{Event, LinkDevice};
use seccomp::Seccomp;
use std::collections::BTreeSet;
use std::fmt;
use std::num::NonZeroU8;
use std::ops::RangeInclusive;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};
use std::thread;
use virtio_device::{Blk, BlkConfig, Endpoints, Net, VirtioDevice, VirtioPci, Vsock};
use vm_config::{Mac, PortError, State, Status, Wire};
use vm_device::bus::{MmioAddress, MmioAddressOffset, PioAddress, PioAddressOffset};
use vm_device::{DeviceMmio, DevicePio};
use vm_memory::{GuestMemoryBackend, GuestMemoryMmap, GuestMemoryRegion};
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

/// Where a device goes, which some kinds of device can only be one of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Placement {
    RootBus,
    Port,
}

/// The PCI Express hierarchy, and what it takes to add devices to it.
/// It claims PCI configuration I/O ports, ECAM and the device memory
/// windows.
#[derive(Debug)]
pub(crate) struct DeviceManager {
    host: Features,
    map: Map,
    root: Mutex<RootComplex>,
    /// The root buses' devices but for those the VMM adds itself, and
    /// what was last put in each port: it may be gone since. Locked after
    /// `root`.
    devices: Mutex<Vec<vm_config::Device>>,
    msi_sender: MsiSender,
    mem: GuestMemoryMmap,
    slots: AtomicU16,
    registry: Arc<dyn Doorbells>,
    /// The doorbells the hypervisor signals: those the root complex can
    /// reach as configuration last left it.
    doorbells: Mutex<Vec<Doorbell>>,
    /// The IOMMU, if a root port has one.
    iommu: OnceLock<Iommu>,
    /// How requests from the devices on links route, for their links.
    routing: Arc<RwLock<Routing>>,
    /// What devices on links signal: one may be gone without being
    /// unplugged, have an error, or a port blocked its request.
    events: Sender<Event>,
    /// For the devices' workers.
    seccomp: Seccomp,
    /// Of a disk whose configuration does not say.
    disk_queues: u8,
}

impl DeviceManager {
    /// With a thread that empties the slots of devices that are gone, and
    /// has ports log and route the errors of devices on links.
    pub(crate) fn new(
        host: Features,
        map: Map,
        msi_sender: MsiSender,
        mem: GuestMemoryMmap,
        registry: Arc<dyn Doorbells>,
        seccomp: Seccomp,
        cpus: u8,
    ) -> Arc<Self> {
        let (events, rx) = mpsc::channel();
        Arc::new_cyclic(|dm: &Weak<Self>| {
            let dm = Weak::clone(dm);
            thread::spawn(move || {
                while let Ok(event) = rx.recv() {
                    let Some(dm) = dm.upgrade() else {
                        continue;
                    };
                    match event {
                        Event::Gone => dm.detect_removals(),
                        Event::AcsViolation(v) => dm.port_error(&v.port, |port| {
                            port.acs_violation(v.header, v.completed);
                        }),
                        Event::Poisoned { port, header } => {
                            dm.port_error(&port, |port| port.poisoned(header));
                        }
                        Event::Error => dm.root.lock().unwrap().route_errors(),
                    }
                }
            });
            Self {
                root: Mutex::new(RootComplex::new(map.ecam.clone())),
                map,
                host,
                devices: Mutex::default(),
                msi_sender,
                mem,
                slots: AtomicU16::new(1),
                registry,
                doorbells: Mutex::default(),
                iommu: OnceLock::new(),
                routing: Arc::default(),
                events,
                seccomp,
                disk_queues: cpus.min(host.disk_queues),
            }
        })
    }

    fn detect_removals(&self) {
        let mut root = self.root.lock().unwrap();
        for status in root.ports() {
            if let Some(port) = root.port(&status.id) {
                port.detect_removal();
            }
        }
        root.route_errors();
        self.sync(&root);
    }

    /// Has port `id` log an error, and routes the message it sends.
    fn port_error(&self, id: &str, log: impl FnOnce(&mut Port)) {
        let mut root = self.root.lock().unwrap();
        if let Some(port) = root.port(id) {
            log(port);
            root.route_errors();
        }
    }

    /// Puts a virtio device the VMM makes itself in the next slot of bus 0;
    /// returns its address.
    pub(crate) fn add(&self, dev: Box<dyn VirtioDevice>) -> anyhow::Result<Bdf> {
        let dev = self.virtio(dev, Placement::RootBus)?;
        let n = self.root.lock().unwrap().add(0, dev)?;
        Ok(Bdf::new(0, n, 0))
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
    fn sync(&self, root: &RootComplex) {
        self.sync_doorbells(root);
        *self.routing.write().unwrap() = root.routing();
        match self.iommu.get() {
            Some(Iommu::Virtio { endpoints, .. }) => endpoints.sync(root.translated()),
            Some(Iommu::Intel(_, unit)) => unit.sync(root.translated()),
            None => {}
        }
    }

    /// Registers the doorbells `root` can now reach, and unregisters the
    /// rest.
    fn sync_doorbells(&self, root: &RootComplex) {
        let now = root.doorbells();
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

    /// Adds the root buses' devices: a root port on NUMA node n > 0 to
    /// that node's own host bridge, the rest to bus 0, and `iommu` if a
    /// root port has one: a virtio-iommu after them. Then numbers the
    /// buses as firmware would.
    pub(crate) fn boot(
        &self,
        mut pci: Vec<vm_config::Device>,
        iommu: vm_config::Iommu,
    ) -> anyhow::Result<()> {
        pci.iter_mut().for_each(give_macs);
        self.check_ids(&pci, None)?;
        let built = pci
            .iter()
            .map(|dev| self.build(dev, Placement::RootBus))
            .collect::<anyhow::Result<Vec<_>>>()?;
        let mut root = self.root.lock().unwrap();
        for (dev, built) in pci.iter().zip(built) {
            let node = if let vm_config::Device::RootPort(rp) = dev {
                rp.numa
            } else {
                0
            };
            root.add(node, built)?;
        }
        if pci
            .iter()
            .any(|d| matches!(d, vm_config::Device::RootPort(rp) if rp.iommu))
        {
            let iommu = match iommu {
                vm_config::Iommu::Virtio => {
                    let endpoints = Arc::new(Endpoints::new(
                        self.map.msi.clone(),
                        mappings_max(&self.mem),
                    ));
                    let dev = Box::new(virtio_device::Iommu::new(Arc::clone(&endpoints)));
                    let n = root.add(0, self.virtio(dev, Placement::RootBus)?)?;
                    Iommu::Virtio {
                        at: Bdf::new(0, n, 0),
                        endpoints,
                    }
                }
                vm_config::Iommu::Intel => {
                    let at = self.map.vtd.as_ref().context("no place for VT-d")?.start;
                    let unit = RemappingUnit::new(
                        self.mem.clone(),
                        self.msi_sender.clone(),
                        self.shared(),
                    );
                    Iommu::Intel(at, Arc::new(unit))
                }
            };
            self.iommu
                .set(iommu)
                .map_err(|_| anyhow!("the devices boot once"))?;
        }
        root.number_buses()?;
        self.sync(&root);
        *self.devices.lock().unwrap() = pci;
        Ok(())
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
    fn access(&self, config_write: bool, f: impl FnOnce(&mut RootComplex)) {
        let mut root = self.root.lock().unwrap();
        f(&mut root);
        if config_write {
            self.sync(&root);
        }
    }

    /// Hot-adds `dev`, with everything below it, to a slot; in place of
    /// what is in it, if anything, as if swapped and its link retrained.
    pub(crate) fn plug(&self, id: &str, mut dev: vm_config::Device) -> Result<Status, Error> {
        give_macs(&mut dev);
        let old = self.port(id)?.device;
        self.check_ids(std::slice::from_ref(&dev), old.as_ref())?;
        self.host.check(&dev)?;
        if dev.maps_memory() && !self.shared() {
            let e = anyhow!("{dev}: it maps the guest's memory, which takes --shared-memory");
            return Err(Error::Invalid(e));
        }
        let built = self.build(&dev, Placement::Port)?;
        let mut root = self.root.lock().unwrap();
        let port = root.port(id).ok_or_else(|| Error::NoPort(id.into()))?;
        port.replace(built);
        let mut devices = self.devices.lock().unwrap();
        if let Some(slot) = devices.iter_mut().find_map(|d| slot(d, id)) {
            *slot = Some(Box::new(dev));
        }
        drop(devices);
        self.sync(&root);
        drop(root);
        self.port(id)
    }

    /// Presses the slot's attention button; the guest then powers it off.
    pub(crate) fn unplug(&self, id: &str) -> Result<Status, Error> {
        let mut root = self.root.lock().unwrap();
        let port = root.port(id).ok_or_else(|| Error::NoPort(id.into()))?;
        if !port.unplug() {
            return Err(Error::Empty(id.into()));
        }
        self.sync(&root);
        drop(root);
        self.port(id)
    }

    /// As if the port detected `error`, which it reports up the hierarchy.
    pub(crate) fn inject(&self, id: &str, error: PortError) -> Result<Status, Error> {
        let mut root = self.root.lock().unwrap();
        let port = root.port(id).ok_or_else(|| Error::NoPort(id.into()))?;
        if !port.detect(error) {
            return Err(Error::Invalid(anyhow!("{id} cannot detect {error}")));
        }
        root.route_errors();
        drop(root);
        self.port(id)
    }

    /// Removes every device, as each may have a socket to remove or requests
    /// in flight; a vCPU that still runs finds none.
    pub(crate) fn remove_devices(&self) {
        *self.root.lock().unwrap() = RootComplex::new(self.map.ecam.clone());
    }

    pub(crate) fn config(&self) -> Vec<vm_config::Device> {
        self.devices(&self.root.lock().unwrap().ports())
    }

    /// `devices`, without those gone from `ports`.
    fn devices(&self, ports: &[port::Status]) -> Vec<vm_config::Device> {
        let empty = ports.iter().filter(|p| p.state == port::State::Empty);
        let empty: BTreeSet<&str> = empty.map(|p| &*p.id).collect();
        let mut devices = self.devices.lock().unwrap().clone();
        for d in &mut devices {
            clear(d, &empty);
        }
        devices
    }

    /// What the devices have counted.
    pub(crate) fn counts(&self) -> Vec<Count> {
        self.root.lock().unwrap().counts()
    }

    pub(crate) fn ports(&self) -> Vec<Status> {
        let ports = self.root.lock().unwrap().ports();
        let mut devices = self.devices(&ports);
        let status = |p: port::Status| Status {
            address: p.address.map(|a| format!("0000:{a}")),
            slot: p.slot,
            buses: p.buses.map(|b| [*b.start(), *b.end()]),
            state: match p.state {
                port::State::Empty => State::Empty,
                port::State::On => State::On,
                port::State::Off => State::Off,
                port::State::Ejecting => State::Ejecting,
            },
            device: (devices.iter_mut().find_map(|d| slot(d, &p.id)))
                .and_then(|d| d.as_deref().cloned()),
            id: p.id,
        };
        ports.into_iter().map(status).collect()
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
    fn check_ids(
        &self,
        devices: &[vm_config::Device],
        replacing: Option<&vm_config::Device>,
    ) -> anyhow::Result<()> {
        let mut ids: BTreeSet<String> = self.ports().into_iter().map(|p| p.id).collect();
        let mut old = Vec::new();
        if let Some(dev) = replacing {
            port_ids(dev, &mut old);
        }
        for id in &old {
            ids.remove(id);
        }
        let mut new = Vec::new();
        for d in devices {
            port_ids(d, &mut new);
        }
        for id in new {
            ensure!(ids.insert(id.clone()), "two ports are {id}");
        }
        Ok(())
    }

    fn build(
        &self,
        dev: &vm_config::Device,
        placement: Placement,
    ) -> anyhow::Result<Box<dyn PciDevice>> {
        Ok(match dev {
            vm_config::Device::RootPort(rp) => {
                ensure!(
                    placement == Placement::RootBus,
                    "root port {}: a root port cannot go in a port",
                    rp.id
                );
                let mut port = Port::root(&rp.id, self.slots(1), self.msi_sender.clone(), rp.iommu);
                if let Some(dev) = &rp.device {
                    port.insert(self.build(dev, Placement::Port)?);
                }
                Box::new(port)
            }
            vm_config::Device::Switch(s) => {
                ensure!(
                    placement == Placement::Port,
                    "switch {}: a switch goes in a port",
                    s.id
                );
                let n = u8::try_from(s.ports.len())
                    .ok()
                    .filter(|n| (1..=32).contains(n))
                    .ok_or_else(|| anyhow!("switch {} needs 1 to 32 ports", s.id))?;
                let mut sw = Switch::new(&s.id, n, self.slots(n.into()), &self.msi_sender);
                for (i, dev) in s.ports.iter().enumerate() {
                    if let Some(dev) = dev {
                        let port = PciDevice::port(&mut sw, &vm_config::port_id(&s.id, i));
                        port.unwrap().insert(self.build(dev, Placement::Port)?);
                    }
                }
                Box::new(sw)
            }
            vm_config::Device::PcieLink(l) => {
                ensure!(
                    placement == Placement::Port,
                    "PCIe link {}: a link goes in a port",
                    l.addr
                );
                let events = self.events.clone();
                let events = Box::new(move |e| drop(events.send(e)));
                let dev = LinkDevice::connect(
                    l.addr.clone(),
                    self.msi_sender.clone(),
                    &self.mem,
                    self.map.msi.clone(),
                    Arc::clone(&self.routing),
                    events,
                )?;
                Box::new(dev)
            }
            #[cfg(target_os = "linux")]
            vm_config::Device::VfioUser(v) => {
                vfio::over_socket(dev, v, &self.msi_sender, &self.mem)?
            }
            #[cfg(target_os = "linux")]
            vm_config::Device::Vfio(v) => vfio::on_host(dev, v, &self.msi_sender, &self.mem)?,
            #[cfg(not(target_os = "linux"))]
            vm_config::Device::VfioUser(_) | vm_config::Device::Vfio(_) => {
                return Err(anyhow!("{dev}: {}", crate::host::NO_VFIO));
            }
            vm_config::Device::Net(n) => {
                let mac = n.mac.unwrap_or_else(Mac::random);
                let net = match &n.wire {
                    Wire::Tap(tap) => Net::open_tap(tap, mac.0, usize::from(n.queues.get()))?,
                    Wire::Socket(path) => Net::connect(path, mac.0)?,
                };
                self.virtio(Box::new(net), placement)?
            }
            vm_config::Device::Disk(d) => {
                let blk = BlkConfig {
                    path: d.path.clone(),
                    readonly: d.readonly,
                    direct: d.direct,
                    queues: d.queues.map_or(self.disk_queues, NonZeroU8::get),
                    serial: d.serial.clone().unwrap_or_default(),
                };
                self.virtio(Box::new(Blk::new(blk)?), placement)?
            }
            vm_config::Device::Vsock(v) => {
                let vsock = Vsock::new(v.cid, v.socket.clone())?;
                self.virtio(Box::new(vsock), placement)?
            }
        })
    }

    fn virtio(
        &self,
        dev: Box<dyn VirtioDevice>,
        placement: Placement,
    ) -> anyhow::Result<Box<dyn PciDevice>> {
        let kind = match placement {
            Placement::RootBus => PortType::Integrated,
            Placement::Port => PortType::Endpoint,
        };
        let pci = VirtioPci::new(dev, kind, &self.mem, self.msi_sender.clone(), self.seccomp)?;
        Ok(Box::new(pci))
    }

    /// Whether a device may map guest RAM.
    fn shared(&self) -> bool {
        self.mem.iter().all(|r| r.file_offset().is_some())
    }

    fn slots(&self, n: u16) -> u16 {
        self.slots.fetch_add(n, Ordering::Relaxed)
    }
}

/// Gives each virtio-net without a MAC address a random one, which its
/// configuration then says.
fn give_macs(dev: &mut vm_config::Device) {
    if let vm_config::Device::Net(n) = dev {
        n.mac.get_or_insert_with(Mac::random);
    }
    for (_, below) in dev.ports_mut() {
        if let Some(d) = below {
            give_macs(d);
        }
    }
}

/// What is in port `id`, at or below `dev`.
fn slot<'a>(
    dev: &'a mut vm_config::Device,
    id: &str,
) -> Option<&'a mut Option<Box<vm_config::Device>>> {
    dev.ports_mut().into_iter().find_map(|(port, below)| {
        if port == id {
            Some(below)
        } else {
            slot(below.as_deref_mut()?, id)
        }
    })
}

/// Empties each port of `empty`.
fn clear(dev: &mut vm_config::Device, empty: &BTreeSet<&str>) {
    for (id, below) in dev.ports_mut() {
        if empty.contains(&*id) {
            *below = None;
        } else if let Some(d) = below {
            clear(d, empty);
        }
    }
}

fn port_ids(dev: &vm_config::Device, out: &mut Vec<String>) {
    for (id, below) in dev.ports() {
        out.push(id);
        if let Some(d) = below {
            port_ids(d, out);
        }
    }
}

impl DeviceMmio for DeviceManager {
    fn mmio_read(&self, base: MmioAddress, offset: MmioAddressOffset, data: &mut [u8]) {
        let addr = base.0 + offset;
        self.access(false, |root| root.mmio(addr, Access::Read(data)));
    }

    fn mmio_write(&self, base: MmioAddress, offset: MmioAddressOffset, data: &[u8]) {
        let addr = base.0 + offset;
        let config_write = self.map.ecam.contains(&addr);
        self.access(config_write, |root| root.mmio(addr, Access::Write(data)));
    }
}

/// `CONFIG_ADDRESS`, and then `CONFIG_DATA`.
impl DevicePio for DeviceManager {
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
