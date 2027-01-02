//! How requests route, as configuration last left the hierarchy.
//!
//! A CPU's go down to a device, by address or by bus; and those of devices on PCI
//! Express links (§6.12.1.1) by address through the switches, with ACS, up
//! to the Root Complex, and their completions by ID.

use crate::Peer;
use crate::device::Slot;
use metrics::{Count, Counter, Value};
use pci::dma::{BarMemory, Requester};
use pci::{Access, Bdf, ConfigRequest, Doorbell};
use pci_spec::acs;
use pci_spec::aer::Error;
use std::ops::ControlFlow::{self, Break, Continue};
use std::ops::RangeInclusive;
use std::sync::{Arc, RwLock};

/// The root buses, and what is on and below them.
#[derive(Clone, Debug, Default)]
pub struct Routing {
    roots: Vec<Root>,
}

#[derive(Clone, Debug)]
pub(crate) struct Root {
    /// None until the buses are numbered.
    pub number: Option<u8>,
    pub devices: Vec<Node>,
}

/// The routing as it is now. A request routes by what it is as the request
/// begins, whatever configuration does meanwhile.
#[derive(Debug, Default)]
pub struct Current(RwLock<Arc<Routing>>);

impl Current {
    pub fn get(&self) -> Arc<Routing> {
        Arc::clone(&self.0.read().unwrap())
    }

    /// Has requests that begin from now on route by `new`; returns what
    /// those before may still.
    pub fn set(&self, new: Routing) -> Arc<Routing> {
        std::mem::replace(&mut *self.0.write().unwrap(), Arc::new(new))
    }
}

/// How many of each error a port has detected.
#[derive(Debug, Default)]
pub struct ErrorCounts([[Counter; 32]; 2]);

impl ErrorCounts {
    pub(crate) fn add(&self, error: Error) {
        self.of(error).add(1);
    }

    const fn of(&self, error: Error) -> &Counter {
        &self.0[error.correctable() as usize][error.bit().trailing_zeros() as usize]
    }
}

/// What a request can route to, or through.
#[derive(Clone, Debug)]
pub enum Node {
    /// A Root Port or a Switch Downstream Port.
    Port {
        id: String,
        bridge: Bridge,
        /// ACS Control.
        acs: u32,
        /// Whether an IOMMU translates its requests, for a Root Port.
        iommu: bool,
        below: Option<Box<Self>>,
        /// What is in its slot while the link is down.
        unlinked: Option<Box<Self>>,
        errors: Arc<ErrorCounts>,
    },
    Switch {
        upstream: Bridge,
        ports: Vec<Self>,
    },
    /// A device on a PCI Express link.
    Link(Arc<dyn Peer>),
    Device(Arc<Slot>),
}

/// What a configuration request goes to.
#[derive(Debug)]
pub(crate) enum Target {
    /// A port or a switch, which is the hierarchy's.
    Bridge,
    Device(Arc<Slot>, ConfigRequest),
    Link(Arc<dyn Peer>, ConfigRequest),
}

/// The requests and buses that a bridge forwards.
#[derive(Clone, Debug)]
pub struct Bridge {
    /// The memory windows, empty if Memory Space is off.
    pub windows: Vec<RangeInclusive<u64>>,
    /// Secondary to Subordinate Bus Number.
    pub buses: Option<RangeInclusive<u8>>,
    pub bus_master: bool,
    /// Whether ARI makes the device number part of the function number.
    pub ari: bool,
    /// Max Payload Size, in bytes.
    pub max_payload: usize,
}

/// Where a request from below goes.
#[derive(Clone, Debug)]
pub enum Destination {
    /// The Root Complex, which translates untranslated requests if `iommu`.
    /// Its root port sends at most `max_payload` bytes in a completion.
    RootComplex {
        iommu: bool,
        max_payload: usize,
    },
    Peer(Arc<dyn Peer>),
    UnsupportedRequest,
    /// Blocked by the ingress port `port`, which completes a non-posted
    /// request with CA (§6.12.5).
    AcsViolation {
        port: String,
    },
}

/// A request blocked as an ACS Violation, for the port to log (§6.12.5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AcsViolation {
    pub port: String,
    pub header: [u32; 4],
    /// Non-posted, so completed with CA.
    pub completed: bool,
}

/// A device that does its own DMA, or whose memory others' may reach.
#[derive(Debug, Default)]
struct Master {
    functions: Vec<Arc<Requester>>,
    /// Whether its requests get to the Root Complex.
    forwarded: bool,
    /// What the Root Complex's requests reach of its BARs.
    memory: Vec<BarMemory>,
}

struct Request<'a> {
    link: &'a Arc<dyn Peer>,
    requester: Bdf,
    addr: u64,
    translated: bool,
}

/// `Continue` once a request passes up through a port: whether the switch
/// above may route it to a peer directly, without ACS redirecting it.
type Hop = ControlFlow<Destination, bool>;

const UR: Destination = Destination::UnsupportedRequest;

impl Bridge {
    pub(crate) fn forwards(&self, addr: u64) -> bool {
        self.windows.iter().any(|w| w.contains(&addr))
    }

    /// What of `below` is still reached through this.
    fn restrict(&self, below: &mut [Master]) {
        for m in below {
            m.forwarded &= self.bus_master && self.buses.is_some();
            m.memory.retain(|b| {
                let last = b.gpa + (b.len - 1);
                (self.windows.iter()).any(|w| w.contains(&b.gpa) && w.contains(&last))
            });
        }
    }

    fn has_bus(&self, bus: u8) -> bool {
        self.buses.as_ref().is_some_and(|b| b.contains(&bus))
    }

    /// How `bdf` crosses the link below: the device on it is device 0
    /// unless ARI makes its device number part of the function number.
    pub(crate) fn route(&self, bdf: Bdf) -> Option<ConfigRequest> {
        let buses = self.buses.as_ref()?;
        if bdf.bus == *buses.start() {
            (bdf.devfn < 8 || self.ari).then_some(ConfigRequest::Type0 {
                bus: bdf.bus,
                function: bdf.devfn,
            })
        } else {
            buses
                .contains(&bdf.bus)
                .then_some(ConfigRequest::Type1(bdf))
        }
    }

    /// Where the device on the link below is.
    fn below_at(&self) -> Option<Bdf> {
        let buses = self.buses.as_ref()?;
        Some(Bdf::new(*buses.start(), 0, 0))
    }

    /// Drops the doorbells from `from` on that this would not forward.
    fn retain(&self, out: &mut Vec<Doorbell>, from: usize) {
        let mut below = out.split_off(from);
        below.retain(|d| self.forwards(d.addr));
        out.append(&mut below);
    }
}

impl Routing {
    /// Routing with `devices` on bus 0.
    pub fn new(devices: Vec<Node>) -> Self {
        let number = Some(0);
        Self::from_roots(vec![Root { number, devices }])
    }

    pub(crate) const fn from_roots(roots: Vec<Root>) -> Self {
        Self { roots }
    }

    fn devices(&self) -> impl Iterator<Item = &Node> {
        self.roots.iter().flat_map(|r| &r.devices)
    }

    /// A CPU's memory request; false if nothing claims `addr`.
    pub(crate) fn memory_request(&self, addr: u64, mut access: Access<'_>) -> bool {
        (self.devices()).any(|d| d.memory_request(addr, access.reborrow()))
    }

    /// What answers a configuration request for `bdf`.
    pub(crate) fn config(&self, bdf: Bdf) -> Option<Target> {
        let root = (self.roots.iter())
            .filter_map(|r| Some((r.number?, &r.devices)))
            .take_while(|&(number, _)| number <= bdf.bus)
            .last();
        let (number, devices) = root?;
        on_bus(number, devices, bdf)
    }

    /// Each doorbell that a CPU's memory write would reach.
    pub fn doorbells(&self) -> Vec<Doorbell> {
        let mut out = Vec::new();
        self.devices().for_each(|d| d.doorbells(&mut out));
        out
    }

    /// The functions whose requests an IOMMU translates.
    pub fn translated(&self) -> Vec<(Bdf, Arc<Requester>)> {
        let mut out = Vec::new();
        for root in &self.roots {
            for (at, d) in root
                .number
                .map(|n| at(n, &root.devices))
                .into_iter()
                .flatten()
            {
                if matches!(d, Node::Port { iommu: true, .. }) {
                    d.requesters(at, &mut out);
                }
            }
        }
        out
    }

    /// Each function that can be given other devices' memory, and what of it
    /// its requests reach through the Root Complex.
    ///
    /// ACS does not change that: without P2P Request Redirect, a switch
    /// routes the same requests to the same peer itself. Only if the ports
    /// above the switch are no bus masters does a request reach a peer and
    /// not the Root Complex, and this leaves that out.
    pub fn bar_access(&self) -> Vec<(Arc<Requester>, Vec<BarMemory>)> {
        let mut all = Vec::new();
        self.devices().for_each(|d| d.masters(&mut all));
        let mut out = Vec::new();
        for (i, m) in all.iter().enumerate() {
            let peers = all
                .iter()
                .enumerate()
                .filter(|&(j, _)| m.forwarded && i != j);
            let memory: Vec<_> = peers.flat_map(|(_, p)| &p.memory).cloned().collect();
            for f in &m.functions {
                out.push((Arc::clone(f), memory.clone()));
            }
        }
        out
    }

    /// What every device has counted.
    pub fn counts(&self) -> Vec<Count> {
        let mut out = Vec::new();
        self.devices().for_each(|d| d.counts(&mut out));
        out.extend(self.translated().iter().map(|(at, requester)| Count {
            name: "iommu_dma_refused_total",
            labels: vec![("function", format!("0000:{at}"))],
            value: Value::Total(requester.refused()),
        }));
        out
    }

    /// The links whose devices' requests route by this.
    pub(crate) fn links(&self) -> Vec<Arc<dyn Peer>> {
        let mut out = Vec::new();
        self.devices().for_each(|d| d.links(&mut out));
        out
    }

    /// Where a memory request from `requester` for `addr`, received on
    /// `link`, goes.
    pub fn upstream(
        &self,
        link: &Arc<dyn Peer>,
        requester: Bdf,
        addr: u64,
        translated: bool,
    ) -> Destination {
        let req = Request {
            link,
            requester,
            addr,
            translated,
        };
        match self.devices().find(|p| p.has(link)) {
            Some(p @ Node::Port { iommu, bridge, .. }) => match p.received(&req) {
                Continue(_) => Destination::RootComplex {
                    iommu: *iommu,
                    max_payload: bridge.max_payload,
                },
                Break(d) => d,
            },
            _ => UR,
        }
    }

    /// The ID of the port above `link`.
    pub fn port(&self, link: &Arc<dyn Peer>) -> Option<&str> {
        self.devices().find_map(|p| p.above(link))
    }

    /// The device a request the Root Complex sends down for `addr` reaches.
    pub fn downstream(&self, addr: u64) -> Option<Arc<dyn Peer>> {
        self.devices().find_map(|p| p.down(addr))
    }

    /// The link a completion for `requester` goes down.
    pub fn requester(&self, requester: Bdf) -> Option<Arc<dyn Peer>> {
        self.devices().find_map(|p| p.by_id(requester))
    }
}

/// Each of the devices of bus `number`, with its address.
fn at(number: u8, devices: &[Node]) -> impl Iterator<Item = (Bdf, &Node)> {
    (devices.iter().enumerate()).map(move |(i, d)| (Bdf::new(number, i as u8, 0), d))
}

/// What of the devices on bus `number`, or below, a configuration request
/// for `bdf` goes to.
fn on_bus(number: u8, devices: &[Node], bdf: Bdf) -> Option<Target> {
    if bdf.bus == number {
        let to = ConfigRequest::Type0 {
            bus: number,
            function: bdf.devfn & 7,
        };
        return devices.get(usize::from(bdf.devfn >> 3))?.target(to);
    }
    let (bridge, below) = devices.iter().find_map(|d| match d {
        Node::Port { bridge, below, .. } if bridge.has_bus(bdf.bus) => Some((bridge, below)),
        Node::Port { .. } | Node::Switch { .. } | Node::Link(_) | Node::Device(_) => None,
    })?;
    below.as_ref()?.target(bridge.route(bdf)?)
}

impl Node {
    /// What of this, or below it, `to` goes to, having crossed the link
    /// above.
    fn target(&self, to: ConfigRequest) -> Option<Target> {
        match (self, to) {
            (Self::Device(d), _) => Some(Target::Device(Arc::clone(d), to)),
            (Self::Link(l), _) => Some(Target::Link(Arc::clone(l), to)),
            (Self::Switch { upstream, ports }, ConfigRequest::Type1(bdf)) => {
                on_bus(*upstream.buses.as_ref()?.start(), ports, bdf)
            }
            (Self::Port { .. } | Self::Switch { .. }, _) => Some(Target::Bridge),
        }
    }

    fn memory_request(&self, addr: u64, mut access: Access<'_>) -> bool {
        match self {
            Self::Port { bridge, below, .. } => {
                bridge.forwards(addr)
                    && (below.as_ref()).is_some_and(|b| b.memory_request(addr, access))
            }
            Self::Switch { upstream, ports } => {
                upstream.forwards(addr)
                    && (ports.iter()).any(|p| p.memory_request(addr, access.reborrow()))
            }
            Self::Link(l) => {
                l.memory_request(addr, access);
                true
            }
            Self::Device(d) => (d.with(|d| d.memory_request(addr, access))).unwrap_or(false),
        }
    }

    fn doorbells(&self, out: &mut Vec<Doorbell>) {
        let from = out.len();
        match self {
            Self::Port { bridge, below, .. } => {
                if let Some(below) = below {
                    below.doorbells(out);
                    bridge.retain(out, from);
                }
            }
            Self::Switch { upstream, ports } => {
                for port in ports {
                    port.doorbells(out);
                }
                upstream.retain(out, from);
            }
            Self::Link(_) => {}
            Self::Device(d) => drop(d.with(|d| d.doorbells(out))),
        }
    }

    /// Appends the functions at or below this, which is at `this`.
    fn requesters(&self, this: Bdf, out: &mut Vec<(Bdf, Arc<Requester>)>) {
        match self {
            Self::Port { bridge, below, .. } => {
                if let (Some(below), Some(this)) = (below, bridge.below_at()) {
                    below.requesters(this, out);
                }
            }
            Self::Switch { upstream, ports } => {
                if let Some(this) = upstream.below_at() {
                    at(this.bus, ports).for_each(|(this, p)| p.requesters(this, out));
                }
            }
            Self::Link(l) => l.requesters(this, out),
            Self::Device(d) => drop(d.with(|d| d.requesters(this, out))),
        }
    }

    fn masters(&self, out: &mut Vec<Master>) {
        let from = out.len();
        match self {
            Self::Port {
                bridge,
                below,
                unlinked,
                ..
            } => {
                if let Some(unlinked) = unlinked {
                    unlinked.masters(out);
                    for m in &mut out[from..] {
                        m.forwarded = false;
                        m.memory.clear();
                    }
                }
                if let Some(below) = below {
                    below.masters(out);
                    bridge.restrict(&mut out[from..]);
                }
            }
            Self::Switch { upstream, ports } => {
                for port in ports {
                    port.masters(out);
                }
                upstream.restrict(&mut out[from..]);
            }
            Self::Link(_) => {}
            Self::Device(d) => {
                let mut m = Master {
                    forwarded: true,
                    ..Master::default()
                };
                let mut functions = Vec::new();
                d.with(|d| {
                    // By any ID: only who they are matters.
                    d.requesters(Bdf::new(0, 0, 0), &mut functions);
                    d.bar_memory(&mut m.memory);
                });
                functions.retain(|(_, f)| f.maps_bars());
                m.functions = functions.into_iter().map(|(_, f)| f).collect();
                if !m.functions.is_empty() || !m.memory.is_empty() {
                    out.push(m);
                }
            }
        }
    }

    fn counts(&self, out: &mut Vec<Count>) {
        match self {
            Self::Port {
                id,
                below,
                unlinked,
                errors,
                ..
            } => {
                // Errors not seen yet too: a rate needs the 0 before the first.
                out.extend(Error::ALL.iter().map(|&error| Count {
                    name: "pcie_port_errors_total",
                    labels: vec![("port", id.clone()), ("error", error.to_string())],
                    value: Value::Total(errors.of(error).get()),
                }));
                below.iter().chain(unlinked).for_each(|d| d.counts(out));
            }
            Self::Switch { ports, .. } => ports.iter().for_each(|p| p.counts(out)),
            Self::Link(_) => {}
            Self::Device(d) => drop(d.with(|d| d.counts(out))),
        }
    }

    fn links(&self, out: &mut Vec<Arc<dyn Peer>>) {
        match self {
            Self::Port {
                below, unlinked, ..
            } => below.iter().chain(unlinked).for_each(|d| d.links(out)),
            Self::Switch { ports, .. } => ports.iter().for_each(|p| p.links(out)),
            Self::Link(l) => out.push(Arc::clone(l)),
            Self::Device(_) => {}
        }
    }

    fn has(&self, link: &Arc<dyn Peer>) -> bool {
        match self {
            Self::Port { below, .. } => below.as_ref().is_some_and(|b| b.has(link)),
            Self::Switch { ports, .. } => ports.iter().any(|p| p.has(link)),
            Self::Link(l) => Arc::ptr_eq(l, link),
            Self::Device(_) => false,
        }
    }

    fn above(&self, link: &Arc<dyn Peer>) -> Option<&str> {
        match self {
            Self::Port { id, below, .. } => match below.as_deref()? {
                Self::Link(l) => Arc::ptr_eq(l, link).then_some(id),
                below @ (Self::Port { .. } | Self::Switch { .. } | Self::Device(_)) => {
                    below.above(link)
                }
            },
            Self::Switch { ports, .. } => ports.iter().find_map(|p| p.above(link)),
            Self::Link(_) | Self::Device(_) => None,
        }
    }

    /// `req`, received from below this port.
    fn received(&self, req: &Request<'_>) -> Hop {
        let Self::Port {
            id,
            bridge,
            acs,
            below,
            ..
        } = self
        else {
            return Break(UR);
        };
        if let Some(Self::Switch { upstream, ports }) = below.as_deref() {
            switch(upstream, ports, req)?;
        }
        if !bridge.bus_master {
            return Break(UR);
        }
        if acs & acs::SOURCE_VALIDATION != 0 && !bridge.has_bus(req.requester.bus)
            || acs & acs::TRANSLATION_BLOCKING != 0 && req.translated
        {
            return Break(Destination::AcsViolation { port: id.clone() });
        }
        Continue(
            acs & acs::P2P_REQUEST_REDIRECT == 0
                || req.translated && acs & acs::DIRECT_TRANSLATED_P2P != 0,
        )
    }

    fn down(&self, addr: u64) -> Option<Arc<dyn Peer>> {
        match self {
            Self::Port { bridge, below, .. } => {
                below.as_ref().filter(|_| bridge.forwards(addr))?.down(addr)
            }
            Self::Switch { upstream, ports } => (upstream.forwards(addr))
                .then(|| ports.iter().find_map(|p| p.down(addr)))
                .flatten(),
            Self::Link(link) => Some(Arc::clone(link)),
            Self::Device(_) => None,
        }
    }

    fn by_id(&self, requester: Bdf) -> Option<Arc<dyn Peer>> {
        match self {
            Self::Port { bridge, below, .. } => match below.as_deref()? {
                Self::Link(link) => bridge
                    .buses
                    .as_ref()
                    .is_some_and(|b| *b.start() == requester.bus)
                    .then(|| Arc::clone(link)),
                below @ (Self::Port { .. } | Self::Switch { .. } | Self::Device(_)) => below
                    .by_id(requester)
                    .filter(|_| bridge.has_bus(requester.bus)),
            },
            Self::Switch { ports, .. } => ports.iter().find_map(|p| p.by_id(requester)),
            Self::Link(_) | Self::Device(_) => None,
        }
    }
}

/// `req`, received on one of the switch's Downstream Ports.
fn switch(upstream: &Bridge, ports: &[Node], req: &Request<'_>) -> ControlFlow<Destination> {
    let addr = req.addr;
    let Some(ingress) = ports.iter().position(|p| p.has(req.link)) else {
        return Break(UR);
    };
    let port @ Node::Port { bridge, acs, .. } = &ports[ingress] else {
        return Break(UR);
    };
    let direct = port.received(req)?;
    let egress = ports
        .iter()
        .position(|p| matches!(p, Node::Port { bridge, .. } if bridge.forwards(addr)));
    match egress {
        Some(e) if direct && e != ingress => {
            Break(ports[e].down(addr).map_or(UR, Destination::Peer))
        }
        _ if bridge.forwards(addr) && acs & acs::UPSTREAM_FORWARDING == 0 => Break(UR),
        _ if !upstream.bus_master => Break(UR),
        // Inverse decode, except for what ACS redirects.
        None if direct && upstream.forwards(addr) => Break(UR),
        _ => Continue(()),
    }
}

#[cfg(test)]
mod tests;
