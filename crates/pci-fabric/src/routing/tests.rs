use super::*;
use crate::{ErrorMessage, PciDevice};
use pci::dma::{Mapper, Mapping};
use std::fs::File;
use std::io;
use vm_memory::FileOffset;

/// A device that never says anything. Of a size, so that no two are one.
#[derive(Debug)]
struct Silent(#[expect(dead_code, reason = "for its size")] u8);

impl Peer for Silent {
    fn config_request(&self, _: ConfigRequest, _: u16, _: Access<'_>) -> bool {
        false
    }
    fn memory_request(&self, _: u64, _: Access<'_>) {}
    fn forward(&self, _: Vec<u32>) -> io::Result<()> {
        Ok(())
    }
    fn is_closed(&self) -> bool {
        false
    }
    fn close(&self) {}
    fn begin_reset(&self) {}
    fn send_reset(&self) {}
    fn await_reset(&self) {}
    fn settle(&self) {}
    fn requesters(&self, _: Bdf, _: &mut Vec<(Bdf, Arc<Requester>)>) {}
    fn take_errors(&self, _: &mut Vec<ErrorMessage>) {}
}

fn link() -> Arc<dyn Peer> {
    Arc::new(Silent(0))
}

fn bridge(window: RangeInclusive<u64>, buses: RangeInclusive<u8>) -> Bridge {
    Bridge {
        windows: vec![window],
        buses: Some(buses),
        bus_master: true,
        ari: false,
        max_payload: 128,
    }
}

/// Port `id` with `acs` on, for `window` and `bus` alone, above `below`.
fn port(id: &str, window: RangeInclusive<u64>, bus: u8, acs: u32, below: Node) -> Node {
    Node::Port {
        id: id.to_owned(),
        bridge: bridge(window, bus..=bus),
        acs,
        iommu: true,
        below: Some(Box::new(below)),
        unlinked: None,
        errors: Arc::default(),
    }
}

const A: Bdf = Bdf::new(3, 0, 0);
const B: Bdf = Bdf::new(4, 0, 0);
const A_BAR: u64 = 0xc000_0000;
const B_BAR: u64 = 0xc010_0000;
const RAM: u64 = 0x1000;

/// Devices A and B below one switch, each port with `acs` on.
fn switched(acs: u32) -> (Routing, Arc<dyn Peer>, Arc<dyn Peer>) {
    let (a, b) = (link(), link());
    let ports = vec![
        port(
            "sw0.0",
            A_BAR..=A_BAR + 0xf_ffff,
            3,
            acs,
            Node::Link(Arc::clone(&a)),
        ),
        port(
            "sw0.1",
            B_BAR..=B_BAR + 0xf_ffff,
            4,
            acs,
            Node::Link(Arc::clone(&b)),
        ),
    ];
    let switch = Node::Switch {
        upstream: bridge(A_BAR..=B_BAR + 0xf_ffff, 2..=4),
        ports,
    };
    let root_port = Node::Port {
        id: "rp0".to_owned(),
        bridge: bridge(A_BAR..=B_BAR + 0xf_ffff, 1..=4),
        acs: 0,
        iommu: true,
        below: Some(Box::new(switch)),
        unlinked: None,
        errors: Arc::default(),
    };
    (Routing::new(vec![root_port]), a, b)
}

fn is_peer(d: &Destination, link: &Arc<dyn Peer>) -> bool {
    matches!(d, Destination::Peer(l) if Arc::ptr_eq(l, link))
}

fn is_ur(d: &Destination) -> bool {
    matches!(d, Destination::UnsupportedRequest)
}

fn to_rc(d: &Destination) -> bool {
    matches!(d, Destination::RootComplex { iommu: true, .. })
}

#[test]
fn a_switch_routes_between_its_ports_without_acs() {
    let (r, a, b) = switched(0);
    assert!(is_peer(&r.upstream(&a, A, B_BAR + 0x40, false), &b));
    assert!(is_peer(&r.upstream(&b, B, A_BAR, true), &a));
    assert!(to_rc(&r.upstream(&a, A, RAM, false)));
}

#[test]
fn acs_redirects_peer_requests_to_the_root_complex() {
    let (r, a, _) = switched(acs::P2P_REQUEST_REDIRECT);
    assert!(to_rc(&r.upstream(&a, A, B_BAR, false)));
    assert!(to_rc(&r.upstream(&a, A, B_BAR, true)));
}

#[test]
fn direct_translated_p2p_lets_translated_requests_through() {
    let (r, a, b) = switched(acs::P2P_REQUEST_REDIRECT | acs::DIRECT_TRANSLATED_P2P);
    assert!(is_peer(&r.upstream(&a, A, B_BAR, true), &b));
    assert!(to_rc(&r.upstream(&a, A, B_BAR, false)));
}

#[test]
fn the_ingress_port_blocks_acs_violations() {
    let (r, a, b) = switched(acs::TRANSLATION_BLOCKING | acs::SOURCE_VALIDATION);
    let by = |d: &Destination, port: &str| matches!(d, Destination::AcsViolation { port: p } if p == port);
    assert!(by(&r.upstream(&a, A, RAM, true), "sw0.0"));
    assert!(
        by(&r.upstream(&a, B, RAM, false), "sw0.0"),
        "B's ID, from A"
    );
    assert!(
        by(&r.upstream(&b, A, RAM, false), "sw0.1"),
        "A's ID, from B"
    );
    assert!(to_rc(&r.upstream(&a, A, RAM, false)));
}

#[test]
fn a_request_for_its_own_port_needs_upstream_forwarding() {
    let (r, a, _) = switched(0);
    assert!(is_ur(&r.upstream(&a, A, A_BAR, false)));
    let (r, a, _) = switched(acs::UPSTREAM_FORWARDING);
    assert!(to_rc(&r.upstream(&a, A, A_BAR, false)));
}

#[test]
fn what_no_port_below_the_switch_claims_is_unsupported() {
    let (mut r, a, _) = switched(0);
    let Node::Port { below, .. } = &mut r.roots[0].devices[0] else {
        panic!("a root port above a switch")
    };
    let Some(Node::Switch { upstream, .. }) = below.as_deref_mut() else {
        panic!("a root port above a switch")
    };
    upstream.windows = vec![A_BAR..=0xcfff_ffff];
    assert!(is_ur(&r.upstream(&a, A, 0xc800_0000, false)));
}

#[test]
fn bus_master_enable_gates_requests_from_below() {
    let (mut r, a, _) = switched(0);
    let Node::Port { bridge, .. } = &mut r.roots[0].devices[0] else {
        panic!("a root port above a switch")
    };
    bridge.bus_master = false;
    assert!(is_ur(&r.upstream(&a, A, RAM, false)));
}

#[test]
fn the_root_complex_routes_down_by_address_and_completions_by_id() {
    let (r, a, b) = switched(0);
    assert!(r.downstream(A_BAR + 8).is_some_and(|l| Arc::ptr_eq(&l, &a)));
    assert!(r.downstream(RAM).is_none());
    assert!(
        r.requester(Bdf::new(4, 0, 2))
            .is_some_and(|l| Arc::ptr_eq(&l, &b))
    );
    assert!(r.requester(Bdf::new(2, 0, 0)).is_none(), "the switch");
}

/// A host's device: it can be given others' memory, and has some at `bar`.
#[derive(Debug)]
struct Passed {
    dma: Arc<Requester>,
    bar: u64,
}

#[derive(Debug)]
struct Iommufd;

impl Mapper for Iommufd {
    fn map(&mut self, _: &Mapping, _: FileOffset) -> io::Result<()> {
        Ok(())
    }
    fn unmap(&mut self, _: u64, _: u64) -> io::Result<()> {
        Ok(())
    }
    fn maps_bars(&self) -> bool {
        true
    }
}

impl PciDevice for Passed {
    fn config_request(&mut self, _: ConfigRequest, _: u16, _: Access<'_>) -> bool {
        false
    }
    fn memory_request(&mut self, _: u64, _: Access<'_>) -> bool {
        false
    }
    fn requesters(&self, at: Bdf, out: &mut Vec<(Bdf, Arc<Requester>)>) {
        out.push((at, Arc::clone(&self.dma)));
    }
    fn bar_memory(&self, out: &mut Vec<BarMemory>) {
        out.push(BarMemory {
            gpa: self.bar,
            len: 0x1000,
            dma_buf: Arc::new(File::open("/dev/null").unwrap()),
            epoch: 0,
        });
    }
}

fn passed(bar: u64) -> Node {
    let ram = guest_ram::shared(std::slice::from_ref(&(0..0x1_0000))).unwrap();
    let dma = Arc::new(Requester::new(ram, Some(Box::new(Iommufd))).unwrap());
    Node::Device(Arc::new(Slot::new(Box::new(Passed { dma, bar }))))
}

const C: Bdf = Bdf::new(6, 0, 0);
const C_BAR: u64 = 0xd000_0000;
const MIB: u64 = 1 << 20;

/// A and B below a switch, and C below a root port of its own, with each
/// port's ACS Control `acs`; what each then reaches, once `change` is made
/// to the root ports, of which the first has the switch.
fn reached(acs: u32, change: fn(&mut [Node])) -> [Vec<u64>; 3] {
    let ports = vec![
        port("sw0.0", A_BAR..=A_BAR + MIB - 1, A.bus, acs, passed(A_BAR)),
        port("sw0.1", B_BAR..=B_BAR + MIB - 1, B.bus, acs, passed(B_BAR)),
    ];
    let upstream = bridge(A_BAR..=B_BAR + MIB - 1, 2..=4);
    let mut roots = [
        port(
            "rp0",
            A_BAR..=B_BAR + MIB - 1,
            1,
            acs,
            Node::Switch { upstream, ports },
        ),
        port("rp1", C_BAR..=C_BAR + MIB - 1, C.bus, acs, passed(C_BAR)),
    ];
    change(&mut roots);
    let access = Routing::new(roots.into()).bar_access();
    let addresses = access
        .iter()
        .map(|(_, bars)| bars.iter().map(|b| b.gpa).collect());
    addresses.collect::<Vec<_>>().try_into().unwrap()
}

fn bridge_of(port: &mut Node) -> &mut Bridge {
    let Node::Port { bridge, .. } = port else {
        panic!("{port:?}");
    };
    bridge
}

/// The bridge of A's port, below `rp0`.
fn above_a(rp0: &mut Node) -> &mut Bridge {
    let Node::Port { below, .. } = rp0 else {
        panic!("{rp0:?}");
    };
    let Some(Node::Switch { ports, .. }) = below.as_deref_mut() else {
        panic!("no switch");
    };
    bridge_of(&mut ports[0])
}

#[test]
fn hosts_devices_reach_each_other_whatever_acs_redirects() {
    let all = [vec![B_BAR, C_BAR], vec![A_BAR, C_BAR], vec![A_BAR, B_BAR]];
    for acs in [0, acs::P2P_REQUEST_REDIRECT, acs::SOURCE_VALIDATION] {
        assert_eq!(reached(acs, |_| ()), all);
    }
}

#[test]
fn hosts_devices_reach_only_what_every_port_forwards() {
    let off = reached(0, |r| {
        above_a(&mut r[0]).bus_master = false;
    });
    assert_eq!(off, [vec![], vec![A_BAR, C_BAR], vec![A_BAR, B_BAR]]);
    let off = reached(0, |r| bridge_of(&mut r[0]).bus_master = false);
    assert_eq!(off, [vec![], vec![], vec![A_BAR, B_BAR]]);
    let off = reached(0, |r| bridge_of(&mut r[1]).windows.clear());
    assert_eq!(off, [vec![B_BAR], vec![A_BAR], vec![A_BAR, B_BAR]]);
    let part = reached(0, |r| {
        bridge_of(&mut r[1]).windows = vec![C_BAR..=C_BAR + 0x7ff];
    });
    assert_eq!(part, [vec![B_BAR], vec![A_BAR], vec![A_BAR, B_BAR]]);
    let unnumbered = reached(0, |r| bridge_of(&mut r[1]).buses = None);
    assert_eq!(unnumbered[2], [0; 0]);
}

/// Also told so: it may have reached some before.
#[test]
fn a_hosts_device_whose_link_is_down_reaches_nothing() {
    let down = reached(0, |r| {
        if let Node::Port {
            below, unlinked, ..
        } = &mut r[1]
        {
            std::mem::swap(below, unlinked);
        }
    });
    assert_eq!(down, [vec![B_BAR], vec![A_BAR], vec![]]);
}
