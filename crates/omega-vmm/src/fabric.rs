//! The PCI Express hierarchy as it is while the VM runs: what the guest, the
//! REST API and the devices themselves reach it through.

use crate::device_factory::DeviceFactory;
use anyhow::{anyhow, ensure};
use machine::acpi;
use metrics::Count;
use pci::{Access, Bdf, Doorbell, Doorbells};
use pci_fabric::Node;
use pci_fabric::port::{self, Port};
use pci_fabric::root::{Hierarchy, RootComplex};
use pci_fabric::routing::Current;
use pcie_link_device::Event;
use std::collections::BTreeSet;
use std::fmt;
use std::ops::{Range, RangeInclusive};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, OnceLock};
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
    Occupied(String),
    Invalid(anyhow::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoPort(id) => write!(f, "no port {id}"),
            Self::Empty(id) => write!(f, "{id} is empty"),
            Self::Occupied(id) => write!(f, "{id} is occupied: unplug its device first"),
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
///
/// A change is done once the call that makes it returns: a register write,
/// or a device plugged in or out. The hierarchy changes first, and then,
/// with it unlocked, the doorbells, what the host's devices reach of each
/// other and the IOMMU follow. They follow what the hierarchy is by then, so
/// of two changes at once the later prevails.
#[derive(Debug)]
pub(crate) struct Fabric {
    root: RootComplex<vm_config::Device>,
    ecam: Range<u64>,
    /// The 64-bit memory that the host bridges share.
    mmio64: Range<u64>,
    /// The root buses' devices but for those the VMM adds itself, their
    /// ports empty: they stay as they were booted.
    booted: OnceLock<Vec<vm_config::Device>>,
    registry: Arc<dyn Doorbells>,
    /// The doorbells the hypervisor signals: those the root complex can
    /// reach as configuration last left it.
    doorbells: Mutex<Vec<Doorbell>>,
    /// The IOMMU, if a root port has one.
    iommu: OnceLock<Iommu>,
    /// For one thread at a time to tell the IOMMU of its functions, and
    /// those of what they reach.
    translated: Mutex<()>,
}

impl Fabric {
    /// Bus 0 alone, with ECAM at `ecam`; has the hypervisor signal the
    /// doorbells it can, by `registry`.
    pub(crate) fn new(
        ecam: Range<u64>,
        mmio64: Range<u64>,
        registry: Arc<dyn Doorbells>,
    ) -> Arc<Self> {
        Arc::new(Self {
            root: RootComplex::new(ecam.clone()),
            ecam,
            mmio64,
            booted: OnceLock::new(),
            registry,
            doorbells: Mutex::default(),
            iommu: OnceLock::new(),
            translated: Mutex::new(()),
        })
    }

    pub(crate) const fn routing(&self) -> &Arc<Current> {
        self.root.routing()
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
            Event::Error => self.root.route_errors(),
        }
    }

    fn detect_removals(&self) {
        let mut root = self.root.change();
        for status in root.ports() {
            if let Some(port) = root.port_mut(&status.id) {
                port.detect_removal();
            }
        }
        drop(root);
        self.root.route_errors();
        self.follow();
    }

    /// Has port `id` log an error, and routes the message it sends; None if
    /// there is no such port.
    pub(crate) fn port_error<R>(
        &self,
        id: &str,
        log: impl FnOnce(&mut Port<vm_config::Device>) -> R,
    ) -> Option<R> {
        let logged = self.root.change().port_mut(id).map(log)?;
        self.root.route_errors();
        Some(logged)
    }

    /// Changes what is in port `id`; None if there is no such port.
    pub(crate) fn change_port<R>(
        &self,
        id: &str,
        change: impl FnOnce(&mut Port<vm_config::Device>) -> R,
    ) -> Option<R> {
        let changed = self.root.change().port_mut(id).map(change)?;
        self.follow();
        Some(changed)
    }

    /// Puts a device the VMM makes itself in the next slot of bus 0.
    pub(crate) fn add(&self, device: Node<vm_config::Device>) -> anyhow::Result<()> {
        self.root.change().add(0, device)?;
        Ok(())
    }

    /// The IOMMU as ACPI describes it.
    pub(crate) fn iommu(&self) -> Option<acpi::Iommu> {
        let ports = self.root.hierarchy().ports();
        let ports = ports.into_iter().filter(|p| p.iommu);
        Some(match self.iommu.get()? {
            &Iommu::Virtio { at, .. } => {
                acpi::Iommu::Virtio(at, ports.filter_map(|p| p.buses).collect())
            }
            Iommu::Intel(at, _) => {
                acpi::Iommu::Intel(*at, ports.filter_map(|p| p.address).collect())
            }
        })
    }

    /// The VT-d remapping unit, if it is the IOMMU.
    pub(crate) fn remapping_unit(&self) -> Option<Arc<RemappingUnit>> {
        match self.iommu.get()? {
            Iommu::Intel(_, unit) => Some(Arc::clone(unit)),
            Iommu::Virtio { .. } => None,
        }
    }

    /// Has the hypervisor signal the doorbells that are now reached, and no
    /// others, the host's devices reach the BARs they now may, and the IOMMU
    /// translate the functions there now are.
    fn follow(&self) {
        self.sync_doorbells();
        let _translated = self.translated.lock().unwrap();
        for (function, bars) in self.root.routing().get().bar_access() {
            function.reach_bars(bars);
        }
        let now = || self.root.routing().get().translated();
        match self.iommu.get() {
            Some(Iommu::Virtio { endpoints, .. }) => endpoints.sync(now()),
            Some(Iommu::Intel(_, unit)) => unit.sync(now()),
            None => {}
        }
    }

    fn sync_doorbells(&self) {
        let mut was = self.doorbells.lock().unwrap();
        let now = self.root.routing().get().doorbells();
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
        self.root.hierarchy().host_bridges()
    }

    /// Adds the root buses' devices, of `factory`'s making: a root port on
    /// NUMA node n > 0 to that node's own host bridge, the rest to bus 0,
    /// and `iommu` if a root port has one: a virtio-iommu after them. Then
    /// configures the bridges as firmware would.
    pub(crate) fn boot(
        &self,
        factory: &DeviceFactory,
        mut pci: Vec<vm_config::Device>,
        iommu: vm_config::Iommu,
    ) -> anyhow::Result<()> {
        pci.iter_mut().for_each(vm_config::Device::give_macs);
        self.check_ids(&pci)?;
        let built = pci
            .iter()
            .map(|dev| factory.build(dev, pci::config_space::PortType::Integrated))
            .collect::<anyhow::Result<Vec<_>>>()?;
        let mut root = self.root.change();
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
        self.configure(&mut root)?;
        drop(root);
        self.follow();
        let booted = pci.iter().map(vm_config::Device::with_empty_ports);
        self.booted
            .set(booted.collect())
            .map_err(|_| anyhow!("the devices boot once"))
    }

    /// Numbers the buses and gives each root port memory, as firmware would.
    fn configure(&self, root: &mut Hierarchy<vm_config::Device>) -> anyhow::Result<()> {
        root.number_buses()?;
        let n = root.host_bridges().len();
        let windows: Vec<_> = (0..n).map(|i| acpi::share(&self.mmio64, i, n)).collect();
        root.assign_memory(&windows);
        Ok(())
    }

    /// Resets every device in place, and configures them again.
    pub(crate) fn reset(&self) -> anyhow::Result<()> {
        self.root.reset();
        // The devices' doorbells and DMA end before the IOMMU lets go.
        self.follow();
        if let Some(unit) = self.remapping_unit() {
            unit.reset();
        }
        self.configure(&mut self.root.change())?;
        self.follow();
        Ok(())
    }

    /// Removes every device, as each may have a socket to remove or requests
    /// in flight; a vCPU that still runs finds none.
    pub(crate) fn remove_devices(&self) {
        self.root.change().clear();
    }

    /// The root buses' devices, with what is now in each port.
    pub(crate) fn config(&self) -> Vec<vm_config::Device> {
        let root = self.root.hierarchy();
        let booted = self.booted.get().into_iter().flatten();
        booted.map(|dev| with_ports(&root, dev)).collect()
    }

    /// What the devices have counted.
    pub(crate) fn counts(&self) -> Vec<Count> {
        self.root.routing().get().counts()
    }

    pub(crate) fn ports(&self) -> Vec<Status> {
        let root = self.root.hierarchy();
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

    /// Whether the IOMMU translates DMA from port `id`.
    pub(crate) fn behind_iommu(&self, id: &str) -> bool {
        self.config().iter().any(|dev| {
            matches!(dev, vm_config::Device::RootPort(rp) if rp.iommu)
                && dev.port_ids().iter().any(|port| port == id)
        })
    }

    /// Checks that `devices` add no port of an ID there is.
    pub(crate) fn check_ids(&self, devices: &[vm_config::Device]) -> anyhow::Result<()> {
        let mut ids: BTreeSet<String> = self.ports().into_iter().map(|p| p.id).collect();
        for id in devices.iter().flat_map(vm_config::Device::port_ids) {
            ensure!(ids.insert(id.clone()), "two ports are {id}");
        }
        Ok(())
    }
}

/// `dev`, with what is in each port of `root` at or below it.
fn with_ports(root: &Hierarchy<vm_config::Device>, dev: &vm_config::Device) -> vm_config::Device {
    let mut dev = dev.clone();
    for (id, below) in dev.ports_mut() {
        *below = (root.port(&id).and_then(Port::config)).map(|d| Box::new(with_ports(root, d)));
    }
    dev
}

/// `port` of `root`, as the REST API gives it.
fn status(root: &Hierarchy<vm_config::Device>, port: port::Status) -> Status {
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
        self.root.mmio(base.0 + offset, Access::Read(data));
    }

    fn mmio_write(&self, base: MmioAddress, offset: MmioAddressOffset, data: &[u8]) {
        let addr = base.0 + offset;
        self.root.mmio(addr, Access::Write(data));
        if self.ecam.contains(&addr) {
            self.follow();
        }
    }
}

/// `CONFIG_ADDRESS`, and then `CONFIG_DATA`.
impl DevicePio for Fabric {
    fn pio_read(&self, base: PioAddress, offset: PioAddressOffset, data: &mut [u8]) {
        self.root.pio(base.0 + offset, Access::Read(data));
    }

    fn pio_write(&self, base: PioAddress, offset: PioAddressOffset, data: &[u8]) {
        self.root.pio(base.0 + offset, Access::Write(data));
        if offset >= 4 {
            self.follow();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypervisor::Arch;
    use machine::Arch as _;
    use pci::config_space::{ConfigSpace, PciId};
    use pci::dma::{BarMemory, Mapper, Mapping, Requester};
    use pci::{ConfigRequest, recording_msi_sender};
    use pci_fabric::PciDevice;
    use pci_spec::{self as spec, BRIDGE_SBR, CMD_BUS_MASTER, CMD_MEM, pcie};
    use pcie_link::tlp::DeviceRequest;
    use pcie_link::{Addr, Message, Stream};
    use seccomp::Seccomp;
    use serde_json::json;
    use std::fs::File;
    use std::io;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::Receiver;
    use std::time::{Duration, Instant};
    use vm_memory::{Bytes, FileOffset, GuestAddress, GuestMemoryMmap};

    const COMMAND: u64 = spec::COMMAND as u64;
    const BAR0: u64 = spec::BAR0 as u64;
    const BRIDGE_CONTROL: u64 = spec::BRIDGE_CONTROL as u64;

    const ROOT_PORT: Bdf = Bdf::new(0, 1, 0);
    /// Of the disk, after the host bridge and the root port.
    const DISK: Bdf = Bdf::new(0, 2, 0);
    /// Of the device on the link, below the root port.
    const LINKED: Bdf = Bdf::new(1, 0, 0);

    /// What a vCPU or the API does, by name.
    type Other = (&'static str, fn(&Fabric));

    /// A fabric with a disk, and a root port with a device on a link that
    /// takes requests and answers none. What it returns gives the link once
    /// a request has come: until that drops, the link is up.
    fn with_a_stalled_peer(dir: &Path) -> (Arc<Fabric>, Receiver<Stream>) {
        let socket = dir.join("link.sock");
        let listener = Addr::Unix(socket.clone()).listen().unwrap();
        let (tx, stalled) = mpsc::channel();
        thread::spawn(move || {
            let mut link = listener.accept().unwrap();
            Message::read(&mut link).unwrap().unwrap();
            tx.send(link).unwrap();
        });
        let image = dir.join("disk.img");
        std::fs::write(&image, [0; 512]).unwrap();
        let pci = json!([
            {"type": "root_port", "id": "rp0",
             "device": {"type": "pcie_link", "addr": format!("unix:{}", socket.display())}},
            {"type": "disk", "path": image},
        ]);
        let mem = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x10000)]).unwrap();
        (boot(pci, &mem, Arc::new(())), stalled)
    }

    /// A machine of `pci` and `mem`.
    fn boot(
        pci: serde_json::Value,
        mem: &GuestMemoryMmap,
        doorbells: Arc<dyn Doorbells>,
    ) -> Arc<Fabric> {
        try_boot(pci, mem, doorbells).unwrap()
    }

    fn try_boot(
        pci: serde_json::Value,
        mem: &GuestMemoryMmap,
        doorbells: Arc<dyn Doorbells>,
    ) -> anyhow::Result<Arc<Fabric>> {
        let fabric = Fabric::new(Arch::MAP.ecam, machine::mmio64(46), doorbells);
        let (msi_sender, mem) = (recording_msi_sender().0, mem.clone());
        let factory = DeviceFactory::new(&fabric, &Arch::MAP, msi_sender, mem, Seccomp::On, 1);
        let pci = serde_json::from_value(pci).unwrap();
        fabric.boot(&factory, pci, vm_config::Iommu::Virtio)?;
        Ok(fabric)
    }

    #[test]
    fn no_fs_boots_behind_an_iommu() {
        let fs = json!({"type": "fs", "socket": "/none.sock", "tag": "share"});
        let switch = json!({"type": "switch", "id": "sw0", "ports": [fs]});
        let mem = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x10000)]).unwrap();
        for device in [fs, switch] {
            let pci = json!([{"type": "root_port", "id": "rp0", "iommu": true, "device": device}]);
            let refused = try_boot(pci, &mem, Arc::new(())).unwrap_err().to_string();
            assert!(refused.contains("would bypass the IOMMU"), "{refused}");
        }
    }

    /// Where the function's first capability is, a port's PCI Express one.
    fn capability(fabric: &Fabric, at: Bdf) -> u64 {
        let mut pointer = [0];
        let function = MmioAddress(Arch::MAP.ecam.start + (u64::from(at.id()) << 12));
        fabric.mmio_read(function, spec::CAP_PTR.into(), &mut pointer);
        pointer[0].into()
    }

    /// The function's ID, read as a vCPU reads it.
    fn id(fabric: &Fabric, at: Bdf) -> u32 {
        let mut id = [0; 4];
        let function = MmioAddress(Arch::MAP.ecam.start + (u64::from(at.id()) << 12));
        fabric.mmio_read(function, 0, &mut id);
        u32::from_le_bytes(id)
    }

    /// A write of a vCPU's to the function's register at `reg`.
    fn write(fabric: &Fabric, at: Bdf, reg: u64, value: u32) {
        let function = MmioAddress(Arch::MAP.ecam.start + (u64::from(at.id()) << 12));
        fabric.mmio_write(function, reg, &value.to_le_bytes());
    }

    /// Has a vCPU do `access`, which waits for the peer, and checks that
    /// everything else goes on meanwhile.
    fn nothing_waits_for(name: &str, access: fn(&Fabric)) {
        let dir = std::env::temp_dir().join(format!("omega-vmm-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (fabric, stalled) = with_a_stalled_peer(&dir);
        let vcpu = {
            let fabric = Arc::clone(&fabric);
            thread::spawn(move || access(&fabric))
        };
        let link = stalled.recv_timeout(Duration::from_secs(5)).unwrap();
        // For the vCPU to fill the socket, if it is to.
        thread::sleep(Duration::from_millis(500));
        assert!(!vcpu.is_finished(), "it waits for the peer");

        let (tx, done) = mpsc::channel();
        let others: [Other; 4] = [
            ("another device's read", |f| assert_ne!(id(f, DISK), !0)),
            ("another device's write", |f| write(f, DISK, 4, 0)),
            ("the metrics", |f| assert!(!f.counts().is_empty())),
            ("the ports", |f| assert_eq!(f.ports().len(), 1)),
        ];
        for (name, other) in others {
            let (fabric, tx) = (Arc::clone(&fabric), tx.clone());
            thread::spawn(move || {
                other(&fabric);
                tx.send(name).unwrap();
            });
        }
        let answered: BTreeSet<_> = (0..others.len())
            .map_while(|_| done.recv_timeout(Duration::from_secs(2)).ok())
            .collect();
        // The link goes down, which ends the wait whatever held it up.
        drop(link);
        vcpu.join().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(answered, others.map(|(name, _)| name).into());
    }

    #[test]
    fn nothing_waits_for_a_peer_that_does_not_answer() {
        nothing_waits_for("answer", |f| assert_eq!(id(f, LINKED), !0));
    }

    #[test]
    fn nothing_waits_for_a_peer_that_does_not_read() {
        nothing_waits_for("read", |f| {
            let window = Arch::MAP.mmio32.start;
            // The root port's memory window, of 1 MiB, and Memory Space.
            let base = (window >> 16) as u32;
            write(f, ROOT_PORT, 0x20, base << 16 | base);
            write(f, ROOT_PORT, 4, 2);
            for _ in 0..1 << 16 {
                f.mmio_write(MmioAddress(window), 0, &[0; 8]);
            }
        });
    }

    /// A machine with a device on a link, whose end of it the test has.
    fn with_a_peer(name: &str) -> (Arc<Fabric>, GuestMemoryMmap, Stream) {
        let socket = std::env::temp_dir().join(format!("omega-{name}-{}.sock", std::process::id()));
        let listener = Addr::Unix(socket.clone()).listen().unwrap();
        let link = thread::spawn(move || listener.accept().unwrap());
        let pci = json!([
            {"type": "root_port", "id": "rp0",
             "device": {"type": "pcie_link", "addr": format!("unix:{}", socket.display())}},
        ]);
        let mem = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x10000)]).unwrap();
        let fabric = boot(pci, &mem, Arc::new(()));
        std::fs::remove_file(socket).unwrap();
        (fabric, mem, link.join().unwrap())
    }

    /// A write of the device on the link's to memory.
    fn dma(link: &mut Stream, addr: u64, value: u32) -> io::Result<()> {
        let data = value.to_le_bytes().to_vec();
        let write = DeviceRequest::Write {
            requester: LINKED,
            addr,
            data,
            translated: false,
        };
        Message::Tlp(write.encode()).write(link)
    }

    fn until(mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(Instant::now() < deadline, "it never happens");
            thread::yield_now();
        }
    }

    const AT: u64 = 0x2000;

    #[test]
    fn no_dma_lands_once_bus_mastering_is_off() {
        let (fabric, mem, mut link) = with_a_peer("bus-master");
        let device = thread::spawn(move || {
            // Until the link goes down.
            (1..).try_for_each(|n| dma(&mut link, AT, n)).unwrap_err();
        });
        let value = || mem.read_obj::<u32>(GuestAddress(AT)).unwrap();
        for _ in 0..200 {
            let before = value();
            write(&fabric, ROOT_PORT, COMMAND, CMD_BUS_MASTER);
            until(|| value() != before);
            write(&fabric, ROOT_PORT, COMMAND, 0);
            let last = value();
            thread::sleep(Duration::from_micros(500));
            assert_eq!(value(), last);
        }
        fabric.remove_devices();
        device.join().unwrap();
    }

    #[test]
    fn a_device_in_reset_makes_nothing_wait_and_reaches_nothing() {
        let (fabric, mem, mut link) = with_a_peer("reset");
        write(&fabric, ROOT_PORT, COMMAND, CMD_BUS_MASTER);
        let began = Instant::now();
        write(&fabric, ROOT_PORT, BRIDGE_CONTROL, BRIDGE_SBR);
        write(&fabric, ROOT_PORT, BRIDGE_CONTROL, 0);
        assert_eq!(fabric.ports().len(), 1);
        assert!(began.elapsed() < Duration::from_secs(5));
        assert_eq!(Message::read(&mut link).unwrap(), Some(Message::Reset));
        dma(&mut link, AT, 1).unwrap();
        Message::Reset.write(&mut link).unwrap();
        dma(&mut link, AT + 4, 2).unwrap();
        let value = |at| mem.read_obj::<u32>(GuestAddress(at)).unwrap();
        until(|| value(AT + 4) == 2);
        assert_eq!(value(AT), 0, "sent in reset");
    }

    #[test]
    fn unplugging_a_device_ends_the_wait_for_it() {
        let (fabric, _, mut link) = with_a_peer("unplug");
        let vcpu = {
            let fabric = Arc::clone(&fabric);
            thread::spawn(move || id(&fabric, LINKED))
        };
        Message::read(&mut link).unwrap().unwrap();
        // Its slot off, it goes at once.
        let slot = capability(&fabric, ROOT_PORT) + u64::from(pcie::SLOTCTL);
        let began = Instant::now();
        write(&fabric, ROOT_PORT, slot, pcie::SLOT_POWER_OFF);
        assert_eq!(fabric.change_port("rp0", Port::unplug), Some(true));
        assert_eq!(vcpu.join().unwrap(), !0);
        assert!(began.elapsed() < Duration::from_secs(5));
        assert_eq!(fabric.port("rp0").unwrap().state, State::Empty);
        assert_eq!(Message::read(&mut link).unwrap(), None, "the link is down");
    }

    /// The doorbells the hypervisor would signal.
    #[derive(Debug, Default)]
    struct Registered(Mutex<BTreeSet<u64>>);

    impl Doorbells for Registered {
        fn register(&self, doorbell: &Doorbell) {
            assert!(self.0.lock().unwrap().insert(doorbell.addr), "twice");
        }

        fn unregister(&self, doorbell: &Doorbell) {
            assert!(self.0.lock().unwrap().remove(&doorbell.addr), "not there");
        }
    }

    /// Two vCPUs each move a disk's BAR while a third reads where both go:
    /// it finds the one disk or the other there, or nothing, and a doorbell
    /// is where its BAR is by the time the write that moves it returns.
    #[test]
    fn bars_and_doorbells_move_together() {
        let dir = std::env::temp_dir().join(format!("omega-vmm-bars-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let disk = |sectors: usize| {
            let image = dir.join(format!("{sectors}.img"));
            std::fs::write(&image, vec![0; 512 * sectors]).unwrap();
            json!({"type": "disk", "path": image})
        };
        let mem = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x10000)]).unwrap();
        let registered = Arc::new(Registered::default());
        let doorbells = Arc::<Registered>::clone(&registered);
        let fabric = boot(json!([disk(1), disk(2)]), &mem, doorbells);
        std::fs::remove_dir_all(&dir).unwrap();

        // Each disk has two places, 64 KiB apart, that the other has not.
        let place = |n: u64, away: bool| {
            Arch::MAP.mmio32.start + 0x10_0000 + n * 0x1_0000 + u64::from(away) * 0x2_0000
        };
        let done = AtomicBool::new(false);
        thread::scope(|s| {
            let movers = [0, 1].map(|n| {
                let (fabric, registered) = (&fabric, &registered);
                s.spawn(move || {
                    let disk = Bdf::new(0, 1 + n as u8, 0);
                    write(fabric, disk, COMMAND, CMD_MEM);
                    for i in 0..2000 {
                        let (to, from) = (place(n, i % 2 == 0), place(n, i % 2 != 0));
                        write(fabric, disk, BAR0, to as u32);
                        let now = registered.0.lock().unwrap().clone();
                        let is_at = |bar: u64| now.range(bar..bar + 0x8000).next().is_some();
                        assert!(is_at(to), "moved");
                        assert!(!is_at(from), "gone");
                    }
                })
            });
            let reader = s.spawn(|| {
                let mut found = 0;
                while !done.load(Ordering::Relaxed) {
                    for (n, away) in [(0, false), (0, true), (1, false), (1, true)] {
                        // The disk's capacity, in its configuration.
                        let mut sectors = [0; 8];
                        fabric.mmio_read(MmioAddress(place(n, away)), 0x2000, &mut sectors);
                        let sectors = u64::from_le_bytes(sectors);
                        assert!([n + 1, !0].contains(&sectors), "{sectors:#x}");
                        found += u64::from(sectors != !0);
                    }
                }
                assert!(found > 0);
            });
            let moved = movers.map(thread::ScopedJoinHandle::join);
            done.store(true, Ordering::Relaxed);
            reader.join().unwrap();
            for mover in moved {
                mover.unwrap();
            }
        });
    }

    /// Where a function's I/O address space has a BAR mapped.
    #[derive(Clone, Debug, Default)]
    struct Space(Arc<Mutex<BTreeSet<u64>>>);

    impl Mapper for Space {
        fn map(&mut self, _: &Mapping, _: FileOffset) -> io::Result<()> {
            Ok(())
        }
        fn unmap(&mut self, iova: u64, _: u64) -> io::Result<()> {
            self.0.lock().unwrap().remove(&iova);
            Ok(())
        }
        fn maps_bars(&self) -> bool {
            true
        }
        fn map_bar(&mut self, m: &Mapping, _: &File, _: u64) -> io::Result<()> {
            assert!(self.0.lock().unwrap().insert(m.iova), "twice");
            Ok(())
        }
    }

    /// Stands in for a device of the host's, with 1 MiB of memory at BAR0.
    #[derive(Debug)]
    struct Passed {
        cfg: ConfigSpace,
        dma: Arc<Requester>,
        dma_buf: Arc<File>,
    }

    const MIB: u64 = 1 << 20;

    impl Passed {
        fn new() -> (Self, Space) {
            let id = PciId {
                vendor: 0x1234,
                device: 1,
                class: 0x0012_0000,
                revision: 0,
            };
            let mut cfg = ConfigSpace::endpoint(id, 0, 0);
            cfg.bar(spec::BAR0, MIB, 0);
            let ram = guest_ram::shared(std::slice::from_ref(&(0..0x10000))).unwrap();
            let space = Space::default();
            let dma = Requester::new(ram, Some(Box::new(space.clone()))).unwrap();
            let passed = Self {
                cfg,
                dma: Arc::new(dma),
                dma_buf: Arc::new(File::open("/dev/null").unwrap()),
            };
            (passed, space)
        }
    }

    impl PciDevice for Passed {
        fn config_request(&mut self, _: ConfigRequest, off: u16, access: Access<'_>) -> bool {
            self.cfg.access(off, access);
            true
        }
        fn memory_request(&mut self, _: u64, _: Access<'_>) -> bool {
            false
        }
        fn requesters(&self, at: Bdf, out: &mut Vec<(Bdf, Arc<Requester>)>) {
            out.push((at, Arc::clone(&self.dma)));
        }
        fn bar_memory(&self, out: &mut Vec<BarMemory>) {
            let gpa = self.cfg.bar_address(spec::BAR0);
            if self.cfg.mem_enabled() && gpa != 0 {
                out.push(BarMemory {
                    gpa,
                    len: MIB,
                    dma_buf: Arc::clone(&self.dma_buf),
                    epoch: 0,
                });
            }
        }
    }

    /// Each reaches the other's BAR where it is, by the time the write that
    /// moves it returns, for as long as it is there.
    #[test]
    fn hosts_devices_reach_each_others_bars_as_the_guest_places_them() {
        let pci = json!([{"type": "root_port", "id": "rp0"}, {"type": "root_port", "id": "rp1"}]);
        let mem = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x10000)]).unwrap();
        let fabric = boot(pci, &mem, Arc::new(()));
        let [a, b] = ["rp0", "rp1"].map(|id| {
            let (device, space) = Passed::new();
            let config = json!({"type": "disk", "path": "/dev/null"});
            let config = serde_json::from_value(config).unwrap();
            let device: Box<dyn PciDevice> = Box::new(device);
            (fabric.change_port(id, |port| port.insert(device, config))).unwrap();
            space
        });
        let reached = |s: &Space| s.0.lock().unwrap().iter().copied().collect::<Vec<_>>();

        let ports = [Bdf::new(0, 1, 0), Bdf::new(0, 2, 0)];
        // Of two places for its BAR.
        let place = |n: u64, away: u64| Arch::MAP.mmio32.start + (2 * n + away) * MIB;
        let buses = ports.map(|port| {
            let mut buses = [0; 4];
            let function = Arch::MAP.ecam.start + (u64::from(port.id()) << 12);
            fabric.mmio_read(MmioAddress(function), 0x18, &mut buses);
            buses[1]
        });
        let devices = buses.map(|bus| Bdf::new(bus, 0, 0));
        for n in [0, 1] {
            let (base, limit) = (place(n, 0) >> 16, place(n, 1) >> 16);
            let port = ports[n as usize];
            write(&fabric, port, 0x20, (limit << 16 | base) as u32);
            write(&fabric, port, COMMAND, CMD_MEM | CMD_BUS_MASTER);
            write(&fabric, devices[n as usize], BAR0, place(n, 0) as u32);
        }
        assert!(reached(&a).is_empty() && reached(&b).is_empty());
        for device in devices {
            write(&fabric, device, COMMAND, CMD_MEM);
        }
        assert_eq!(reached(&a), [place(1, 0)]);
        assert_eq!(reached(&b), [place(0, 0)]);

        // Both at once, as two vCPUs may.
        thread::scope(|s| {
            for (n, peer) in [(0, &b), (1, &a)] {
                let fabric = &fabric;
                s.spawn(move || {
                    for i in 1..=500 {
                        let to = place(n, i % 2);
                        write(fabric, devices[n as usize], BAR0, to as u32);
                        assert_eq!(reached(peer), [to]);
                    }
                });
            }
        });

        write(&fabric, ports[0], COMMAND, CMD_MEM);
        assert_eq!(reached(&a), [0; 0], "its port is no bus master");
        assert_eq!(reached(&b), [place(0, 0)]);
        write(&fabric, ports[0], COMMAND, CMD_MEM | CMD_BUS_MASTER);
        assert_eq!(reached(&a), [place(1, 0)]);
        write(&fabric, devices[1], COMMAND, 0);
        assert_eq!(reached(&a), [0; 0], "its memory is off");

        let slot = capability(&fabric, ports[0]) + u64::from(pcie::SLOTCTL);
        write(&fabric, ports[0], slot, pcie::SLOT_POWER_OFF);
        assert_eq!(fabric.change_port("rp0", Port::unplug), Some(true));
        assert_eq!(reached(&b), [0; 0], "it is gone");
    }
}
