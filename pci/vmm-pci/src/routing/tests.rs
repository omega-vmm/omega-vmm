use super::*;
use pcie_link::{Addr, Host, Stream};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

struct NoHost;

impl Host for NoHost {
    fn read(&mut self, _: Bdf, _: u64, _: &mut [u8]) -> bool {
        false
    }
    fn write(&mut self, _: Bdf, _: u64, _: &[u8]) {}
    fn is_msi(&self, _: u64) -> bool {
        false
    }
    fn msi(&mut self, _: u64, _: u32) {}
}

/// A link to a device that never says anything, for as long as the test
/// runs.
fn link() -> Arc<DownstreamPort> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    static DEVICES: Mutex<Vec<Stream>> = Mutex::new(Vec::new());
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let sock = std::env::temp_dir().join(format!("vmm-pci-{}-{n}.sock", std::process::id()));
    let addr = Addr::Unix(sock.clone());
    let listener = addr.listen().unwrap();
    let device = std::thread::spawn(move || listener.accept().unwrap());
    let port = DownstreamPort::connect(&addr, Duration::ZERO, NoHost).unwrap();
    DEVICES.lock().unwrap().push(device.join().unwrap());
    drop(std::fs::remove_file(&sock));
    Arc::new(port)
}

fn bridge(window: RangeInclusive<u64>, buses: RangeInclusive<u8>) -> Bridge {
    Bridge {
        windows: vec![window],
        buses: Some(buses),
        master: true,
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
    }
}

const A: Bdf = Bdf::new(3, 0, 0);
const B: Bdf = Bdf::new(4, 0, 0);
const A_BAR: u64 = 0xc000_0000;
const B_BAR: u64 = 0xc010_0000;
const RAM: u64 = 0x1000;

/// Devices A and B below one switch, each port with `acs` on.
fn switched(acs: u32) -> (Routing, Arc<DownstreamPort>, Arc<DownstreamPort>) {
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
    };
    (Routing::new(vec![root_port]), a, b)
}

fn is_peer(d: &Destination, link: &Arc<DownstreamPort>) -> bool {
    matches!(d, Destination::Peer(l) if Arc::ptr_eq(l, link))
}

fn is(d: &Destination, status: CplStatus) -> bool {
    matches!(d, Destination::Rejected(s) if *s == status)
}

fn to_rc(d: &Destination) -> bool {
    matches!(d, Destination::RootComplex { iommu: true })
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
    let ur = CplStatus::UnsupportedRequest;
    let (r, a, _) = switched(0);
    assert!(is(&r.upstream(&a, A, A_BAR, false), ur));
    let (r, a, _) = switched(acs::UPSTREAM_FORWARDING);
    assert!(to_rc(&r.upstream(&a, A, A_BAR, false)));
}

#[test]
fn what_no_port_below_the_switch_claims_is_unsupported() {
    let (mut r, a, _) = switched(0);
    let Node::Port { below, .. } = &mut r.root_ports[0] else {
        panic!("a root port above a switch")
    };
    let Some(Node::Switch { upstream, .. }) = below.as_deref_mut() else {
        panic!("a root port above a switch")
    };
    upstream.windows = vec![A_BAR..=0xcfff_ffff];
    let ur = CplStatus::UnsupportedRequest;
    assert!(is(&r.upstream(&a, A, 0xc800_0000, false), ur));
}

#[test]
fn bus_master_enable_gates_requests_from_below() {
    let (mut r, a, _) = switched(0);
    let Node::Port { bridge, .. } = &mut r.root_ports[0] else {
        panic!("a root port above a switch")
    };
    bridge.master = false;
    let ur = CplStatus::UnsupportedRequest;
    assert!(is(&r.upstream(&a, A, RAM, false), ur));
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
