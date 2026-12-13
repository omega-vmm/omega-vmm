use crate::config::{Device, Status};
use crate::layout::ECAM;
use crate::pci::config_space::PortType;
use crate::pci::port::Port;
use crate::pci::root::RootComplex;
use crate::pci::switch::Switch;
use crate::pci::{self, Access, Doorbell, IoEvents, Irq};
use crate::vfio::{Client, Vfio, VfioDevice};
use crate::virtio::{Blk, Net, VirtioDevice, VirtioPci};
use anyhow::{anyhow, ensure};
use std::collections::BTreeSet;
use std::fmt;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU16, Ordering};
use vm_memory::GuestMemoryMmap;

/// Why a port cannot be changed as asked.
#[derive(Debug)]
pub(crate) enum Error {
    NoPort(String),
    Occupied(String),
    Empty(String),
    Invalid(anyhow::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoPort(id) => write!(f, "no port {id}"),
            Self::Occupied(id) => write!(f, "{id} is occupied"),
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

/// The PCI Express hierarchy, and what it takes to add devices to it.
#[derive(Debug)]
pub(crate) struct Fabric {
    root: Mutex<RootComplex>,
    irq: Irq,
    mem: GuestMemoryMmap,
    slots: AtomicU16,
    io_events: IoEvents,
    /// The doorbells the hypervisor signals: those the root complex can
    /// reach as configuration last left it.
    doorbells: Mutex<Vec<Doorbell>>,
}

impl Fabric {
    pub(crate) fn new(irq: Irq, mem: GuestMemoryMmap, io_events: IoEvents) -> Self {
        Self {
            root: Mutex::default(),
            irq,
            mem,
            slots: AtomicU16::new(1),
            io_events,
            doorbells: Mutex::default(),
        }
    }

    /// Puts a virtio device the VMM makes itself in the next slot of bus 0.
    pub(crate) fn add(&self, dev: Box<dyn VirtioDevice>) -> anyhow::Result<()> {
        let dev = self.virtio(dev, true)?;
        self.root.lock().unwrap().add(dev)
    }

    /// Registers the doorbells `root` can now reach, and unregisters the
    /// rest.
    fn sync_doorbells(&self, root: &RootComplex) {
        let now = root.doorbells();
        let mut was = self.doorbells.lock().unwrap();
        for d in was.iter().filter(|d| !now.contains(d)) {
            self.io_events.set(d, false);
        }
        for d in now.iter().filter(|d| !was.contains(d)) {
            self.io_events.set(d, true);
        }
        *was = now;
    }

    /// Adds bus 0's devices, then numbers the buses as firmware would.
    pub(crate) fn boot(&self, pci: &[Device]) -> anyhow::Result<()> {
        self.check_ids(pci)?;
        let built = pci
            .iter()
            .map(|dev| self.build(dev, true))
            .collect::<anyhow::Result<Vec<_>>>()?;
        let mut root = self.root.lock().unwrap();
        for dev in built {
            root.add(dev)?;
        }
        root.number_buses();
        Ok(())
    }

    pub(crate) fn mmio(&self, addr: u64, access: Access<'_>) {
        let cfg_write = access.is_write() && ECAM.contains(&addr);
        self.access(cfg_write, |root| root.mmio(addr, access));
    }

    pub(crate) fn pio(&self, port: u16, access: Access<'_>) {
        let cfg_write = access.is_write() && port >= 0xcfc;
        self.access(cfg_write, |root| root.pio(port, access));
    }

    /// A configuration write can change what the bridges forward.
    fn access(&self, cfg_write: bool, f: impl FnOnce(&mut RootComplex)) {
        let mut root = self.root.lock().unwrap();
        f(&mut root);
        if cfg_write {
            self.sync_doorbells(&root);
        }
    }

    /// Hot-adds `dev`, with everything below it, to an empty slot.
    pub(crate) fn plug(&self, id: &str, dev: &Device) -> Result<Status, Error> {
        if self.port(id)?.device.is_some() {
            return Err(Error::Occupied(id.into()));
        }
        self.check_ids(std::slice::from_ref(dev))?;
        let built = self.build(dev, false)?;
        let mut root = self.root.lock().unwrap();
        let port = root.port(id).ok_or_else(|| Error::NoPort(id.into()))?;
        port.plug(built).map_err(|_| Error::Occupied(id.into()))?;
        self.sync_doorbells(&root);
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
        self.sync_doorbells(&root);
        drop(root);
        self.port(id)
    }

    pub(crate) fn config(&self) -> Vec<Device> {
        self.root.lock().unwrap().config()
    }

    pub(crate) fn ports(&self) -> Vec<Status> {
        self.root.lock().unwrap().ports()
    }

    pub(crate) fn port(&self, id: &str) -> Result<Status, Error> {
        let port = self.ports().into_iter().find(|p| p.id == id);
        port.ok_or_else(|| Error::NoPort(id.into()))
    }

    pub(crate) fn device(&self, id: &str) -> Result<Device, Error> {
        let device = self.port(id)?.device;
        device.ok_or_else(|| Error::Empty(id.into()))
    }

    /// Fails if any port `devices` would add has the ID of another.
    fn check_ids(&self, devices: &[Device]) -> anyhow::Result<()> {
        let mut ids: BTreeSet<String> = self.ports().into_iter().map(|p| p.id).collect();
        let mut new = Vec::new();
        for d in devices {
            port_ids(d, &mut new);
        }
        for id in new {
            ensure!(ids.insert(id.clone()), "two ports are {id}");
        }
        Ok(())
    }

    fn build(&self, dev: &Device, on_bus0: bool) -> anyhow::Result<Box<dyn pci::Device>> {
        Ok(match dev {
            Device::RootPort(rp) => {
                ensure!(on_bus0, "root port {}: root ports are on bus 0", rp.id);
                let mut port = Port::root(&rp.id, self.slots(1), self.irq.clone());
                if let Some(dev) = &rp.device {
                    port.insert(self.build(dev, false)?);
                }
                Box::new(port)
            }
            Device::Switch(s) => {
                ensure!(!on_bus0, "switch {}: a switch goes in a port", s.id);
                let n = u8::try_from(s.ports.len())
                    .ok()
                    .filter(|n| (1..=32).contains(n))
                    .ok_or_else(|| anyhow!("switch {} needs 1 to 32 ports", s.id))?;
                let mut sw = Switch::new(&s.id, n, self.slots(n.into()), &self.irq);
                for (i, dev) in s.ports.iter().enumerate() {
                    if let Some(dev) = dev {
                        let port = pci::Device::port(&mut sw, &format!("{}.{i}", s.id));
                        port.unwrap().insert(self.build(dev, false)?);
                    }
                }
                Box::new(sw)
            }
            Device::VfioUser(v) => {
                let pf = Box::new(Client::connect(&v.socket, &self.mem)?);
                let vfs = v
                    .vfs
                    .iter()
                    .map(|s| -> anyhow::Result<Box<dyn Vfio>> {
                        Ok(Box::new(Client::connect(s, &self.mem)?))
                    })
                    .collect::<anyhow::Result<_>>()?;
                Box::new(VfioDevice::new(v.clone(), pf, vfs, &self.irq))
            }
            Device::Net(n) => self.virtio(Box::new(Net::new(n)?), on_bus0)?,
            Device::Disk(d) => self.virtio(Box::new(Blk::new(d)?), on_bus0)?,
        })
    }

    fn virtio(
        &self,
        dev: Box<dyn VirtioDevice>,
        on_bus0: bool,
    ) -> anyhow::Result<Box<dyn pci::Device>> {
        let kind = if on_bus0 {
            PortType::Integrated
        } else {
            PortType::Endpoint
        };
        let pci = VirtioPci::new(dev, kind, self.mem.clone(), self.irq.clone())?;
        Ok(Box::new(pci))
    }

    fn slots(&self, n: u16) -> u16 {
        self.slots.fetch_add(n, Ordering::Relaxed)
    }
}

fn port_ids(dev: &Device, out: &mut Vec<String>) {
    let below = match dev {
        Device::RootPort(rp) => {
            out.push(rp.id.clone());
            rp.device.as_deref().into_iter().collect()
        }
        Device::Switch(s) => {
            out.extend((0..s.ports.len()).map(|n| format!("{}.{n}", s.id)));
            s.ports.iter().flatten().collect()
        }
        Device::VfioUser(_) | Device::Net(_) | Device::Disk(_) => Vec::new(),
    };
    for d in below {
        port_ids(d, out);
    }
}
