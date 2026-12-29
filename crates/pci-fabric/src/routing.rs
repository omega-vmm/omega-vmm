//! How requests from devices on PCI Express links route (§6.12.1.1), as
//! configuration last left the hierarchy: by address through the switches,
//! with ACS, up to the Root Complex; completions by ID.

use pci::Bdf;
use pci_spec::acs;
use pcie_link::DownstreamPort;
use std::ops::ControlFlow::{self, Break, Continue};
use std::ops::RangeInclusive;
use std::sync::Arc;

/// The root ports, and what is below them.
#[derive(Clone, Debug, Default)]
pub struct Routing {
    root_ports: Vec<Node>,
}

/// A device that routes requests from below: a port, a switch or a link.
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
    },
    Switch {
        upstream: Bridge,
        ports: Vec<Self>,
    },
    /// A device on a PCI Express link.
    Link(Arc<DownstreamPort>),
}

/// The requests and buses that a bridge forwards.
#[derive(Clone, Debug)]
pub struct Bridge {
    /// The memory windows, empty if Memory Space is off.
    pub windows: Vec<RangeInclusive<u64>>,
    /// Secondary to Subordinate Bus Number.
    pub buses: Option<RangeInclusive<u8>>,
    pub bus_master: bool,
}

/// Where a request from below goes.
#[derive(Clone, Debug)]
pub enum Destination {
    /// The Root Complex, which translates untranslated requests if `iommu`.
    RootComplex {
        iommu: bool,
    },
    Peer(Arc<DownstreamPort>),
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

struct Request<'a> {
    link: &'a Arc<DownstreamPort>,
    requester: Bdf,
    addr: u64,
    translated: bool,
}

/// `Continue` once a request passes up through a port: whether the switch
/// above may route it to a peer directly, without ACS redirecting it.
type Hop = ControlFlow<Destination, bool>;

const UR: Destination = Destination::UnsupportedRequest;

impl Bridge {
    fn forwards(&self, addr: u64) -> bool {
        self.windows.iter().any(|w| w.contains(&addr))
    }

    fn has_bus(&self, bus: u8) -> bool {
        self.buses.as_ref().is_some_and(|b| b.contains(&bus))
    }
}

impl Routing {
    /// Routing through `root_ports`, each a [`Node::Port`].
    pub const fn new(root_ports: Vec<Node>) -> Self {
        Self { root_ports }
    }

    /// Where a memory request from `requester` for `addr`, received on
    /// `link`, goes.
    pub fn upstream(
        &self,
        link: &Arc<DownstreamPort>,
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
        match self.root_ports.iter().find(|p| p.has(link)) {
            Some(p @ Node::Port { iommu, .. }) => match p.received(&req) {
                Continue(_) => Destination::RootComplex { iommu: *iommu },
                Break(d) => d,
            },
            _ => UR,
        }
    }

    /// The ID of the port above `link`.
    pub fn port(&self, link: &Arc<DownstreamPort>) -> Option<&str> {
        self.root_ports.iter().find_map(|p| p.above(link))
    }

    /// The device a request the Root Complex sends down for `addr` reaches.
    pub fn downstream(&self, addr: u64) -> Option<Arc<DownstreamPort>> {
        self.root_ports.iter().find_map(|p| p.down(addr))
    }

    /// The link a completion for `requester` goes down.
    pub fn requester(&self, requester: Bdf) -> Option<Arc<DownstreamPort>> {
        self.root_ports.iter().find_map(|p| p.by_id(requester))
    }
}

impl Node {
    fn has(&self, link: &Arc<DownstreamPort>) -> bool {
        match self {
            Self::Port { below, .. } => below.as_ref().is_some_and(|b| b.has(link)),
            Self::Switch { ports, .. } => ports.iter().any(|p| p.has(link)),
            Self::Link(l) => Arc::ptr_eq(l, link),
        }
    }

    fn above(&self, link: &Arc<DownstreamPort>) -> Option<&str> {
        match self {
            Self::Port { id, below, .. } => match below.as_deref()? {
                Self::Link(l) => Arc::ptr_eq(l, link).then_some(id),
                below @ (Self::Port { .. } | Self::Switch { .. }) => below.above(link),
            },
            Self::Switch { ports, .. } => ports.iter().find_map(|p| p.above(link)),
            Self::Link(_) => None,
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

    fn down(&self, addr: u64) -> Option<Arc<DownstreamPort>> {
        match self {
            Self::Port { bridge, below, .. } => {
                below.as_ref().filter(|_| bridge.forwards(addr))?.down(addr)
            }
            Self::Switch { upstream, ports } => (upstream.forwards(addr))
                .then(|| ports.iter().find_map(|p| p.down(addr)))
                .flatten(),
            Self::Link(link) => Some(Arc::clone(link)),
        }
    }

    fn by_id(&self, requester: Bdf) -> Option<Arc<DownstreamPort>> {
        match self {
            Self::Port { bridge, below, .. } => match below.as_deref()? {
                Self::Link(link) => bridge
                    .buses
                    .as_ref()
                    .is_some_and(|b| *b.start() == requester.bus)
                    .then(|| Arc::clone(link)),
                below @ (Self::Port { .. } | Self::Switch { .. }) => below
                    .by_id(requester)
                    .filter(|_| bridge.has_bus(requester.bus)),
            },
            Self::Switch { ports, .. } => ports.iter().find_map(|p| p.by_id(requester)),
            Self::Link(_) => None,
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
