//! How the hierarchy routes what the devices on PCI Express links send up, as
//! configuration last left it: requests by address and completions by ID,
//! through the switches and the Root Complex.
//!
//! A switch routes a request from one of its Downstream Ports to the peer
//! port whose windows claim it, unless that port's ACS redirects it
//! upstream; everything else goes up to the Root Complex, where an IOMMU
//! translates it unless it is translated already, and the Root Complex
//! routes it to memory or down a root port. A peer is a device on a PCI
//! Express link; requests for the VMM's own devices go nowhere.

use crate::Bdf;
use pci_spec::acs;
use pcie_link::DownstreamPort;
use pcie_link::tlp::CplStatus;
use std::ops::RangeInclusive;
use std::sync::Arc;

/// The root ports, and what is below them.
#[derive(Clone, Debug, Default)]
pub struct Routing {
    root_ports: Vec<Node>,
}

/// What a device on a root bus, or below a port, is to routing.
#[derive(Clone, Debug)]
pub enum Node {
    /// A root port or a switch's Downstream Port.
    Port {
        /// Its ID, as configuration names it.
        id: String,
        /// What the port forwards.
        bridge: Bridge,
        /// ACS Control.
        acs: u32,
        /// Whether an IOMMU translates its requests: of a root port.
        iommu: bool,
        /// The device in its slot, if routing reaches it.
        below: Option<Box<Self>>,
    },
    /// The Upstream Port and the Downstream Ports, by device number.
    Switch {
        /// What the Upstream Port forwards.
        upstream: Bridge,
        /// The Downstream Ports.
        ports: Vec<Self>,
    },
    /// A device on a PCI Express link.
    Link(Arc<DownstreamPort>),
}

/// What a bridge forwards.
#[derive(Clone, Debug)]
pub struct Bridge {
    /// The memory windows, if memory space is on: requests within go down.
    pub windows: Vec<RangeInclusive<u64>>,
    /// The secondary to the subordinate bus, once they are set.
    pub buses: Option<RangeInclusive<u8>>,
    /// Bus Master Enable: requests from below go up.
    pub master: bool,
}

/// Where a request from below goes.
#[derive(Clone, Debug)]
pub enum Destination {
    /// The Root Complex, through the IOMMU unless `iommu` is false or the
    /// request is translated.
    RootComplex { iommu: bool },
    /// The device on a link, at the address it was for.
    Peer(Arc<DownstreamPort>),
    /// Nowhere: a read completes with this status.
    Rejected(CplStatus),
    /// Nowhere: the port `port` blocks it as an ACS Violation, and as its
    /// Completer completes a read with CA (§6.12.5).
    AcsViolation { port: String },
}

/// A request a port blocked as an ACS Violation, for the port to log and
/// signal (§6.12.5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AcsViolation {
    /// The port's ID.
    pub port: String,
    /// The request's header, for the Header Log.
    pub header: [u32; 4],
    /// Whether it was a Non-Posted Request, which the port completed with
    /// CA.
    pub completed: bool,
}

/// A request on its way up.
struct Up<'a> {
    link: &'a Arc<DownstreamPort>,
    requester: Bdf,
    addr: u64,
    translated: bool,
}

/// How far a request from below gets.
enum Hop {
    /// It came up past a port, routed directly by the switch above unless
    /// ACS redirects it.
    Up {
        direct: bool,
    },
    Done(Destination),
}

const UR: Destination = Destination::Rejected(CplStatus::UnsupportedRequest);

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

    /// Where a memory request for `addr` that came up `link` from
    /// `requester` goes, the address translated already if `translated`.
    pub fn upstream(
        &self,
        link: &Arc<DownstreamPort>,
        requester: Bdf,
        addr: u64,
        translated: bool,
    ) -> Destination {
        let req = Up {
            link,
            requester,
            addr,
            translated,
        };
        let root_port = self.root_ports.iter().find(|p| p.has(link));
        match root_port {
            Some(p @ Node::Port { iommu, .. }) => match p.received(&req) {
                Hop::Up { .. } => Destination::RootComplex { iommu: *iommu },
                Hop::Done(d) => d,
            },
            _ => UR,
        }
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
    /// Whether `link` is this node or below it.
    fn has(&self, link: &Arc<DownstreamPort>) -> bool {
        match self {
            Self::Port { below, .. } => below.as_ref().is_some_and(|b| b.has(link)),
            Self::Switch { ports, .. } => ports.iter().any(|p| p.has(link)),
            Self::Link(l) => Arc::ptr_eq(l, link),
        }
    }

    /// What becomes of `req`, received from below this port.
    fn received(&self, req: &Up<'_>) -> Hop {
        let Self::Port {
            id,
            bridge,
            acs,
            below,
            ..
        } = self
        else {
            return Hop::Done(UR);
        };
        if let Some(Self::Switch { upstream, ports }) = below.as_deref()
            && let Hop::Done(d) = switch(upstream, ports, req)
        {
            return Hop::Done(d);
        }
        if !bridge.master {
            return Hop::Done(UR);
        }
        if acs & acs::SOURCE_VALIDATION != 0 && !bridge.has_bus(req.requester.bus)
            || acs & acs::TRANSLATION_BLOCKING != 0 && req.translated
        {
            return Hop::Done(Destination::AcsViolation { port: id.clone() });
        }
        let direct = acs & acs::P2P_REQUEST_REDIRECT == 0
            || req.translated && acs & acs::DIRECT_TRANSLATED_P2P != 0;
        Hop::Up { direct }
    }

    /// The device a request for `addr` reaches, sent down to this node.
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

    /// The link `requester` is on, at or below this node.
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

/// `req`, from below one of the switch's `ports`.
fn switch(upstream: &Bridge, ports: &[Node], req: &Up<'_>) -> Hop {
    let addr = req.addr;
    let Some(ingress) = ports.iter().position(|p| p.has(req.link)) else {
        return Hop::Done(UR);
    };
    let port = &ports[ingress];
    let direct = match port.received(req) {
        Hop::Up { direct } => direct,
        done @ Hop::Done(_) => return done,
    };
    let egress = ports
        .iter()
        .position(|p| matches!(p, Node::Port { bridge, .. } if bridge.forwards(addr)));
    let Node::Port { bridge, acs, .. } = port else {
        return Hop::Done(UR);
    };
    match egress {
        Some(e) if direct && e != ingress => {
            Hop::Done(ports[e].down(addr).map_or(UR, Destination::Peer))
        }
        // Back out the port it came in on.
        _ if bridge.forwards(addr) && acs & acs::UPSTREAM_FORWARDING == 0 => Hop::Done(UR),
        _ if !upstream.master => Hop::Done(UR),
        // Inverse decode: the Upstream Port forwards up only what is not
        // for below it, but what ACS redirects.
        None if direct && upstream.forwards(addr) => Hop::Done(UR),
        _ => Hop::Up { direct: true },
    }
}

#[cfg(test)]
mod tests;
