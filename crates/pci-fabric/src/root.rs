use crate::bus::Bus;
use crate::port::{Port, Status};
use crate::routing::{Current, Root, Routing, Target};
use crate::{HOST_BRIDGE, Node, PciDevice};
use pci::config_space::ConfigSpace;
use pci::{Access, Bdf, ConfigRequest};
use std::fmt::{self, Debug};
use std::ops::{Deref, DerefMut, Range, RangeInclusive};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

/// The Root Complex: the configuration mechanisms that reach every bus, the
/// memory routing down from the CPU, and the hierarchy they reach.
///
/// Any thread may have it carry out a CPU's access. An access goes to its
/// device by the routing current as it begins, and locks that device alone;
/// one that is on a link is not locked, as it may never answer. Only a
/// bridge's configuration locks the hierarchy, and nothing waits for a link
/// while it is locked.
#[derive(Debug)]
pub struct RootComplex<C = ()> {
    hierarchy: Mutex<Hierarchy<C>>,
    routing: Arc<Current>,
    cf8: AtomicU32,
    ecam: Range<u64>,
}

/// The hierarchy, being changed. As this drops, what it has become takes
/// effect: requests route by it, and those of devices that no longer may
/// make them have ended.
#[derive(Debug)]
pub struct Change<'a, C: Debug + Send + 'static = ()> {
    /// Until this drops.
    hierarchy: Option<MutexGuard<'a, Hierarchy<C>>>,
    routing: &'a Current,
}

impl<C: Debug + Send + 'static> Deref for Change<'_, C> {
    type Target = Hierarchy<C>;

    fn deref(&self) -> &Hierarchy<C> {
        self.hierarchy.as_ref().expect("not dropped")
    }
}

impl<C: Debug + Send + 'static> DerefMut for Change<'_, C> {
    fn deref_mut(&mut self) -> &mut Hierarchy<C> {
        self.hierarchy.as_mut().expect("not dropped")
    }
}

impl<C: Debug + Send + 'static> Drop for Change<'_, C> {
    fn drop(&mut self) {
        let Some(mut hierarchy) = self.hierarchy.take() else {
            return;
        };
        let before = self.routing.set(hierarchy.routing());
        before.links().iter().for_each(|l| l.settle());
        hierarchy.set_forwarded();
        drop(hierarchy);
        // Which waits for room on the link.
        self.routing
            .get()
            .links()
            .iter()
            .for_each(|l| l.send_reset());
    }
}

/// The host bridges, one for each NUMA node with a root port, each with
/// its root bus.
///
/// The host bridges are in node order. Node 0's root bus is bus 0; each
/// other's is numbered after the buses below the one before it.
#[derive(Debug)]
pub struct Hierarchy<C = ()> {
    roots: Vec<RootBus<C>>,
    /// The last bus numbered.
    last: u8,
}

/// Why the hierarchy cannot be as asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HierarchyError {
    /// A root bus has 32 devices already.
    RootBusFull { node: u8 },
    /// The hierarchy needs more than 256 buses.
    NoBusNumbers,
}

impl fmt::Display for HierarchyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RootBusFull { node } => write!(f, "node {node}'s root bus is full"),
            Self::NoBusNumbers => f.write_str("out of bus numbers"),
        }
    }
}

impl std::error::Error for HierarchyError {}

#[derive(Debug)]
struct RootBus<C> {
    node: u8,
    /// None until the buses are numbered.
    number: Option<u8>,
    bus: Bus<C>,
}

impl<C: Debug + Send + 'static> RootComplex<C> {
    /// Node 0's host bridge alone, with ECAM at `ecam`.
    pub fn new(ecam: Range<u64>) -> Self {
        let hierarchy = Hierarchy::new();
        let routing = Current::default();
        routing.set(hierarchy.routing());
        Self {
            hierarchy: Mutex::new(hierarchy),
            routing: Arc::new(routing),
            cf8: AtomicU32::new(0),
            ecam,
        }
    }

    /// How requests route.
    pub const fn routing(&self) -> &Arc<Current> {
        &self.routing
    }

    /// The hierarchy as it is.
    pub fn hierarchy(&self) -> impl Deref<Target = Hierarchy<C>> {
        self.hierarchy.lock().unwrap()
    }

    /// The hierarchy, to change.
    pub fn change(&self) -> Change<'_, C> {
        Change {
            hierarchy: Some(self.hierarchy.lock().unwrap()),
            routing: &self.routing,
        }
    }

    /// Resets every device; the buses are to be numbered again.
    pub fn reset(&self) {
        self.cf8.store(0, Ordering::Relaxed);
        self.change().reset();
        for link in self.routing.get().links() {
            link.await_reset();
        }
    }

    /// Delivers the Error Messages that ports have sent to the root ports
    /// above them. Those of integrated endpoints are lost: there is no
    /// Root Complex Event Collector.
    pub fn route_errors(&self) {
        self.hierarchy.lock().unwrap().route_errors();
    }

    fn config_request(&self, bdf: Bdf, reg: u16, access: Access<'_>) {
        let mut access = access.truncate(4 - usize::from(reg & 3));
        let target = self.routing.get().config(bdf);
        let claimed = target.is_some_and(|target| match target {
            Target::Bridge if access.is_write() => {
                (self.change()).config_request(bdf, reg, access.reborrow())
            }
            Target::Bridge => {
                let mut hierarchy = self.hierarchy.lock().unwrap();
                hierarchy.config_request(bdf, reg, access.reborrow())
            }
            Target::Device(slot, to) => slot
                .with(|d| d.config_request(to, reg, access.reborrow()))
                .unwrap_or(false),
            Target::Link(link, to) => link.config_request(to, reg, access.reborrow()),
        });
        if !claimed {
            access.unclaimed();
        }
    }

    /// A CPU memory access: ECAM, or memory below a root port.
    pub fn mmio(&self, addr: u64, mut access: Access<'_>) {
        if self.ecam.contains(&addr) {
            let off = addr - self.ecam.start;
            let bdf = Bdf::from_id((off >> 12) as u16);
            self.config_request(bdf, (off & 0xfff) as u16, access);
        } else if !(self.routing.get()).memory_request(addr, access.reborrow()) {
            access.unclaimed();
        }
    }

    /// Configuration Mechanism #1: `CONFIG_ADDRESS` at 0xcf8, `CONFIG_DATA` at
    /// 0xcfc.
    pub fn pio(&self, port: u16, access: Access<'_>) {
        let cf8 = self.cf8.load(Ordering::Relaxed);
        let enabled = cf8 & 1 << 31 != 0;
        match (port, access) {
            (0xcf8, Access::Read(data)) if data.len() == 4 => {
                data.copy_from_slice(&cf8.to_le_bytes());
            }
            (0xcf8, Access::Write(data)) if data.len() == 4 => {
                let data = data.try_into().unwrap();
                self.cf8.store(u32::from_le_bytes(data), Ordering::Relaxed);
            }
            (0xcfc..=0xcff, access) if enabled => {
                let bdf = Bdf::from_id((cf8 >> 8) as u16);
                let reg = (cf8 & 0xfc | cf8 >> 16 & 0xf00) as u16 | (port & 3);
                self.config_request(bdf, reg, access);
            }
            (_, access) => access.unclaimed(),
        }
    }
}

impl<C: Debug + Send + 'static> Hierarchy<C> {
    fn new() -> Self {
        let host = ConfigSpace::endpoint(HOST_BRIDGE, 0, 0);
        let bus0 = RootBus {
            node: 0,
            number: Some(0),
            bus: Bus(vec![Box::new(HostBridge(host)).into()]),
        };
        Self {
            roots: vec![bus0],
            last: 0,
        }
    }

    /// Removes every device but node 0's host bridge.
    pub fn clear(&mut self) {
        let was = std::mem::replace(self, Self::new());
        was.roots.into_iter().for_each(|r| r.bus.remove());
    }

    /// Puts `node` in the next device number on NUMA node `numa`'s root bus,
    /// adding a host bridge for the node if it has none; returns the device
    /// number.
    pub fn add<N: Into<Node<C>>>(&mut self, numa: u8, node: N) -> Result<u8, HierarchyError> {
        let i = self.roots.binary_search_by_key(&numa, |r| r.node);
        let i = i.unwrap_or_else(|i| {
            let bus = Bus(Vec::new());
            let root = RootBus {
                node: numa,
                number: None,
                bus,
            };
            self.roots.insert(i, root);
            i
        });
        let root = &mut self.roots[i];
        let n = root.bus.0.len();
        if n == 32 {
            return Err(HierarchyError::RootBusFull { node: numa });
        }
        root.bus.0.push(node.into());
        Ok(n as u8)
    }

    fn reset(&mut self) {
        self.roots.iter_mut().for_each(|r| r.bus.reset());
    }

    /// Numbers every bus, as firmware does before the OS boots.
    pub fn number_buses(&mut self) -> Result<(), HierarchyError> {
        let mut next = 0;
        for root in &mut self.roots {
            let number = u8::try_from(next).map_err(|_| HierarchyError::NoBusNumbers)?;
            root.number = Some(number);
            let last = root.bus.number_buses(number, number.into());
            self.last = last.min(255) as u8;
            next = last + 1;
        }
        Ok(())
    }

    /// Shares each host bridge's 64-bit memory, `windows`, among its root
    /// ports, as firmware does before the OS boots: what is plugged in later
    /// gets no more than its root port has.
    ///
    /// The shares are equal, for any device may come to any port, and one is
    /// left for the devices of the root bus. The OS makes the windows of
    /// switches within them, and all those of 32-bit memory.
    pub fn assign_memory(&mut self, windows: &[Range<u64>]) {
        for (root, window) in self.roots.iter_mut().zip(windows) {
            let ports = root.bus.0.iter_mut().filter_map(|n| match n {
                Node::Port(p) => Some(p),
                Node::Device(_) | Node::Link(_) | Node::Switch(_) => None,
            });
            let mut ports: Vec<_> = ports.collect();
            let shares = ports.len() as u64 + 1;
            // A power of two, and so aligned, as BARs are. To align the first
            // takes less than the share that is left over.
            let len = 1 << ((window.end - window.start) / shares).ilog2();
            let mut start = window.start.next_multiple_of(len);
            for port in &mut ports {
                port.set_prefetchable_window(&(start..start + len));
                start += len;
            }
        }
    }

    /// Each host bridge's NUMA node and buses, once they are numbered: from
    /// its root bus to the next host bridge's, or to the last that a slot
    /// reserves. No bus is past that, and x86-64 Linux looks for 32 devices
    /// on each it is told of, an exit each.
    pub fn host_bridges(&self) -> Vec<(u8, RangeInclusive<u8>)> {
        let numbered: Vec<(u8, u8)> = (self.roots.iter())
            .filter_map(|r| Some((r.node, r.number?)))
            .collect();
        let ends = numbered
            .iter()
            .skip(1)
            .map(|&(_, n)| n - 1)
            .chain([self.last]);
        numbered
            .iter()
            .zip(ends)
            .map(|(&(node, start), end)| (node, start..=end))
            .collect()
    }

    /// A configuration request for a bridge; false if there is none.
    fn config_request(&mut self, bdf: Bdf, reg: u16, access: Access<'_>) -> bool {
        let root = (self.roots.iter_mut())
            .filter_map(|r| Some((r.number?, &mut r.bus)))
            .take_while(|&(number, _)| number <= bdf.bus)
            .last();
        root.is_some_and(|(number, bus)| bus.config_request(number, bdf, reg, access))
    }

    /// Tells each device whether the ports above it are bus masters.
    fn set_forwarded(&mut self) {
        (self.roots.iter_mut()).for_each(|r| r.bus.set_forwarded(true));
    }

    pub fn port(&self, id: &str) -> Option<&Port<C>> {
        self.roots.iter().find_map(|r| r.bus.port(id))
    }

    pub fn port_mut(&mut self, id: &str) -> Option<&mut Port<C>> {
        self.roots.iter_mut().find_map(|r| r.bus.port_mut(id))
    }

    fn route_errors(&mut self) {
        let mut lost = Vec::new();
        for root in &mut self.roots {
            if let Some(number) = root.number {
                root.bus.route_errors(number, &mut lost);
            }
        }
    }

    fn devices(&self) -> impl Iterator<Item = &Node<C>> {
        self.roots.iter().flat_map(|r| &r.bus.0)
    }

    /// The buses below each root port whose requests an IOMMU translates.
    pub fn iommu_buses(&self) -> Vec<RangeInclusive<u8>> {
        let ports = self.devices().filter(|d| d.iommu());
        ports.filter_map(Node::buses).collect()
    }

    /// The root ports whose requests an IOMMU translates.
    pub fn iommu_ports(&self) -> Vec<Bdf> {
        (self.roots.iter())
            .filter_map(|r| Some((r.number?, &r.bus.0)))
            .flat_map(|(bus, devices)| {
                let at = move |i: usize| Bdf::new(bus, i as u8, 0);
                (devices.iter().enumerate())
                    .filter(|(_, d)| d.iommu())
                    .map(move |(i, _)| at(i))
            })
            .collect()
    }

    fn routing(&self) -> Routing {
        let root = |r: &RootBus<C>| Root {
            number: r.number,
            devices: r.bus.routing(),
        };
        Routing::from_roots(self.roots.iter().map(root).collect())
    }

    pub fn ports(&self) -> Vec<Status> {
        let mut out = Vec::new();
        for root in &self.roots {
            root.bus.ports(root.number, &mut out);
        }
        out
    }
}

#[derive(Debug)]
struct HostBridge(ConfigSpace);

impl PciDevice for HostBridge {
    fn config_request(&mut self, to: ConfigRequest, off: u16, access: Access<'_>) -> bool {
        let ours = matches!(to, ConfigRequest::Type0 { function: 0, .. });
        if ours {
            self.0.access(off, access);
        }
        ours
    }

    fn memory_request(&mut self, _: u64, _: Access<'_>) -> bool {
        false
    }

    fn reset(&mut self) {
        self.0.reset();
    }
}
