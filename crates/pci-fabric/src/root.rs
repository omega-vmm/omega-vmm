use crate::bus::Bus;
use crate::port::{Port, Status};
use crate::routing::Routing;
use crate::{HOST_BRIDGE, Node, PciDevice};
use metrics::{Count, Value};
use pci::config_space::ConfigSpace;
use pci::dma::Requester;
use pci::{Access, Bdf, ConfigRequest, Doorbell};
use std::fmt::{self, Debug};
use std::ops::{Range, RangeInclusive};
use std::sync::Arc;

/// The host bridges, one for each NUMA node with a root port, each with
/// its root bus; the configuration mechanisms that reach every bus; and
/// the memory routing down from the CPU.
///
/// The host bridges are in node order. Node 0's root bus is bus 0; each
/// other's is numbered after the buses below the one before it.
#[derive(Debug)]
pub struct RootComplex<C = ()> {
    roots: Vec<RootBus<C>>,
    /// The last bus numbered.
    last: u8,
    cf8: u32,
    ecam: Range<u64>,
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
        let host = ConfigSpace::endpoint(HOST_BRIDGE, 0, 0);
        let bus0 = RootBus {
            node: 0,
            number: Some(0),
            bus: Bus(vec![Box::new(HostBridge(host)).into()]),
        };
        Self {
            roots: vec![bus0],
            last: 0,
            cf8: 0,
            ecam,
        }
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

    /// Resets every device; the buses are to be numbered again.
    pub fn reset(&mut self) {
        self.cf8 = 0;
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

    fn config_request(&mut self, bdf: Bdf, reg: u16, access: Access<'_>) {
        let mut access = access.truncate(4 - usize::from(reg & 3));
        let write = access.is_write();
        let root = (self.roots.iter_mut())
            .filter_map(|r| Some((r.number?, &mut r.bus)))
            .take_while(|&(number, _)| number <= bdf.bus)
            .last();
        let claimed = root
            .is_some_and(|(number, bus)| bus.config_request(number, bdf, reg, access.reborrow()));
        if !claimed {
            access.unclaimed();
        }
        if write {
            self.roots
                .iter_mut()
                .for_each(|r| r.bus.set_forwarded(true));
        }
    }

    /// A CPU memory access: ECAM, or memory below a root port.
    pub fn mmio(&mut self, addr: u64, mut access: Access<'_>) {
        if self.ecam.contains(&addr) {
            let off = addr - self.ecam.start;
            let bdf = Bdf::from_id((off >> 12) as u16);
            self.config_request(bdf, (off & 0xfff) as u16, access);
        } else if !self
            .roots
            .iter_mut()
            .any(|r| r.bus.memory_request(addr, access.reborrow()))
        {
            access.unclaimed();
        }
    }

    /// Configuration Mechanism #1: `CONFIG_ADDRESS` at 0xcf8, `CONFIG_DATA` at
    /// 0xcfc.
    pub fn pio(&mut self, port: u16, access: Access<'_>) {
        let enabled = self.cf8 & 1 << 31 != 0;
        match (port, access) {
            (0xcf8, Access::Read(data)) if data.len() == 4 => {
                data.copy_from_slice(&self.cf8.to_le_bytes());
            }
            (0xcf8, Access::Write(data)) if data.len() == 4 => {
                self.cf8 = u32::from_le_bytes(data.try_into().unwrap());
            }
            (0xcfc..=0xcff, access) if enabled => {
                let bdf = Bdf::from_id((self.cf8 >> 8) as u16);
                let reg = (self.cf8 & 0xfc | self.cf8 >> 16 & 0xf00) as u16 | (port & 3);
                self.config_request(bdf, reg, access);
            }
            (_, access) => access.unclaimed(),
        }
    }

    pub fn port(&self, id: &str) -> Option<&Port<C>> {
        self.roots.iter().find_map(|r| r.bus.port(id))
    }

    pub fn port_mut(&mut self, id: &str) -> Option<&mut Port<C>> {
        self.roots.iter_mut().find_map(|r| r.bus.port_mut(id))
    }

    /// Delivers the Error Messages that ports have sent to the root ports
    /// above them. Those of integrated endpoints are lost: there is no
    /// Root Complex Event Collector.
    pub fn route_errors(&mut self) {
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

    pub fn doorbells(&self) -> Vec<Doorbell> {
        let mut out = Vec::new();
        self.roots.iter().for_each(|r| r.bus.doorbells(&mut out));
        out
    }

    /// The buses below each root port whose requests an IOMMU translates.
    pub fn iommu_buses(&self) -> Vec<RangeInclusive<u8>> {
        let ports = self.devices().filter(|d| d.iommu());
        ports.filter_map(Node::buses).collect()
    }

    /// The devices on the numbered root buses, by address, whose requests
    /// an IOMMU translates.
    fn translating(&self) -> impl Iterator<Item = (Bdf, &Node<C>)> {
        (self.roots.iter())
            .filter_map(|r| Some(r.bus.devices(r.number?)))
            .flatten()
            .filter(|(_, d)| d.iommu())
    }

    /// The root ports whose requests an IOMMU translates.
    pub fn iommu_ports(&self) -> Vec<Bdf> {
        self.translating().map(|(at, _)| at).collect()
    }

    /// The functions whose requests an IOMMU translates.
    pub fn translated(&self) -> Vec<(Bdf, Arc<Requester>)> {
        let mut out = Vec::new();
        for (at, d) in self.translating() {
            d.device().requesters(at, &mut out);
        }
        out
    }

    /// How requests and completions from below the root ports route.
    pub fn routing(&self) -> Routing {
        Routing::new(self.devices().filter_map(Node::routing).collect())
    }

    /// What every device has counted.
    pub fn counts(&self) -> Vec<Count> {
        let mut out = Vec::new();
        self.roots.iter().for_each(|r| r.bus.counts(&mut out));
        out.extend(self.translated().iter().map(|(at, requester)| Count {
            name: "iommu_dma_refused_total",
            labels: vec![("function", format!("0000:{at}"))],
            value: Value::Total(requester.refused()),
        }));
        out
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
