use super::*;
use pci::dma::{self, Mapping, Translations, Walker};
use pci::{Bdf, recording_msi_sender};
use pci_fabric::routing::{AcsViolation, Bridge, Node, Routing};
use pci_spec::acs;
use pci_spec::aer::Severity;
use pci_spec::ats::Translation;
use pcie_link::tlp::DeviceRequest;
use pcie_link::{Addr, Message, ROOT};
use pcie_link::{Route, Upstream};
use std::collections::BTreeMap;
use std::ops::{Range, RangeInclusive};
use std::sync::RwLock;
use std::sync::atomic::AtomicU32;
use std::sync::mpsc::{self, Receiver};
use std::time::Instant;
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap, Permissions};

const DATA: u32 = 0x4433_2211;
/// A write here has the device write `DATA` to `DMA` and send an MSI.
const KICK: u64 = 0x8000_0000;
const DMA: u64 = 0x2000;
const MSI: RangeInclusive<u64> = 0xfee0_0000..=0xfeef_ffff;
const EP: Bdf = Bdf::new(1, 0, 0);

const fn function(n: u8) -> ConfigRequest {
    ConfigRequest::Type0 {
        bus: EP.bus,
        function: n,
    }
}

/// What the device's configuration space holds at `reg`: an SR-IOV
/// capability with 2 VFs enabled, and `DATA` everywhere else.
const fn cfg_value(reg: u16) -> u32 {
    match reg {
        0x100 => 0x0001_0010,
        0x108 => sriov::VF_ENABLE,
        0x10c | 0x110 => 0x0002_0002,
        0x114 => 0x0001_0001,
        _ => DATA,
    }
}

/// A device that completes each non-posted request, a memory read's DW n
/// with `DATA + n` and in a completion for each 64 bytes, a configuration
/// read with what `cfg_value` gives, and each Invalidate Request; it passes
/// on every request it gets.
fn device() -> (Addr, Receiver<Request>) {
    let (addr, sock) = socket();
    let listener = addr.listen().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut link = listener.accept().unwrap();
        drop(std::fs::remove_file(&sock));
        while let Ok(Some(m)) = Message::read(&mut link) {
            let tlp = match m {
                Message::Tlp(tlp) => tlp,
                Message::Reset => {
                    Message::Reset.write(&mut link).unwrap();
                    continue;
                }
            };
            let (req, requester, tag) = Request::decode(&tlp).unwrap();
            let data = match req {
                Request::CfgRd { reg, .. } => vec![cfg_value(reg)],
                Request::MemRd { addr, len, .. } => {
                    let data: Vec<u8> = (0..u32::from(len))
                        .flat_map(|n| (DATA + n).to_le_bytes())
                        .collect();
                    for cpl in tlp::read_completions(EP, requester, tag, addr, &data, 128) {
                        Message::Tlp(cpl).write(&mut link).unwrap();
                    }
                    tx.send(req).unwrap();
                    continue;
                }
                Request::CfgWr { .. } => Vec::new(),
                Request::Invalidate { device, itag, .. } => {
                    let done = [
                        0x3200_0000,
                        u32::from(device.id()) << 16 | 0x02,
                        u32::from(ROOT.id()) << 16 | 1,
                        1 << itag,
                    ];
                    Message::Tlp(done.to_vec()).write(&mut link).unwrap();
                    tx.send(req).unwrap();
                    continue;
                }
                Request::MemWr { addr, .. } => {
                    if addr == KICK {
                        for (addr, data) in [(DMA, DATA), (*MSI.start(), 7)] {
                            let w = Request::mem_wr(addr, 0xf, data);
                            Message::Tlp(w.encode(EP, 0)).write(&mut link).unwrap();
                        }
                    }
                    tx.send(req).unwrap();
                    continue;
                }
            };
            let cpl = Completion {
                completer: EP,
                status: CplStatus::Success,
                byte_count: 4,
                requester,
                tag,
                lower_addr: 0,
                data,
                ..Completion::default()
            };
            Message::Tlp(cpl.encode()).write(&mut link).unwrap();
            tx.send(req).unwrap();
        }
    });
    (addr, rx)
}

fn socket() -> (Addr, std::path::PathBuf) {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let sock =
        std::env::temp_dir().join(format!("pcie-link-device-{}-{n}.sock", std::process::id()));
    (Addr::Unix(sock.clone()), sock)
}

fn ram() -> GuestMemoryMmap {
    GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x10000)]).unwrap()
}

/// A root port, for buses `buses` and the memory in `windows`, above `below`.
fn root_port(buses: RangeInclusive<u8>, windows: Vec<RangeInclusive<u64>>, below: Node) -> Node {
    Node::Port {
        id: "rp0".to_owned(),
        bridge: Bridge {
            windows,
            buses: Some(buses),
            bus_master: true,
            ari: false,
            max_payload: 128,
        },
        acs: 0,
        iommu: false,
        below: Some(Box::new(below)),
        unlinked: None,
        errors: Arc::default(),
    }
}

/// Connects to the device at `addr`, below a root port of its own.
fn link_device(addr: Addr, ram: &GuestMemoryMmap, msi_sender: MsiSender) -> Arc<LinkDevice> {
    let routing = Arc::default();
    let d = LinkDevice::connect(
        addr,
        msi_sender,
        &ram.into(),
        MSI,
        Arc::clone(&routing),
        Box::new(|_| ()),
    )
    .unwrap();
    let below = Node::Link(Arc::<LinkDevice>::clone(&d));
    routing.set(Routing::new(vec![root_port(1..=1, Vec::new(), below)]));
    d
}

fn connect(ram: &GuestMemoryMmap) -> (Arc<LinkDevice>, Receiver<Request>, pci::Msis) {
    let (addr, sent) = device();
    let (msi_sender, msis) = recording_msi_sender();
    (link_device(addr, ram, msi_sender), sent, msis)
}

fn reset(d: &LinkDevice) {
    d.begin_reset();
    d.send_reset();
    d.await_reset();
}

fn received(sent: &Receiver<Request>, n: usize) -> Vec<Request> {
    (0..n).map(|_| sent.recv().unwrap()).collect()
}

#[test]
fn configuration_requests_name_the_function_and_lanes() {
    let (d, sent, _) = connect(&ram());
    let mut b = [0; 2];
    let to = function(3);
    assert!(d.config_request(to, 0x12, Access::Read(&mut b)));
    assert_eq!(b, [0x33, 0x44]);
    assert!(d.config_request(to, 0x11, Access::Write(&[0xaa])));
    let bdf = Bdf::new(EP.bus, 0, 3);
    assert_eq!(
        received(&sent, 2),
        [
            Request::CfgRd {
                bdf,
                reg: 0x10,
                be: 0b1100
            },
            Request::CfgWr {
                bdf,
                reg: 0x10,
                be: 0b0010,
                data: 0xaa00
            },
        ]
    );
    assert!(!d.config_request(ConfigRequest::Type1(EP), 0, Access::Read(&mut b)));
}

#[test]
fn an_access_is_one_request() {
    let (d, sent, _) = connect(&ram());
    let mut q = [0; 8];
    d.memory_request(0x9000_0000, Access::Read(&mut q));
    assert_eq!(
        u64::from_le_bytes(q),
        u64::from(DATA + 1) << 32 | u64::from(DATA)
    );
    d.memory_request(0x9000_0003, Access::Write(&[1, 2]));
    assert_eq!(
        received(&sent, 2),
        [
            Request::read(0x9000_0000, 8),
            Request::write(0x9000_0003, &[1, 2]),
        ]
    );
}

#[test]
fn a_read_completed_in_parts_is_whole() {
    let (d, sent, _) = connect(&ram());
    let mut b = [0; 6];
    d.memory_request(0x9000_003e, Access::Read(&mut b));
    let want = [DATA.to_le_bytes(), (DATA + 1).to_le_bytes()].concat();
    assert_eq!(b, want[2..]);
    assert_eq!(received(&sent, 1), [Request::read(0x9000_003e, 6)]);
}

#[test]
fn an_access_across_a_page_is_a_request_on_each_side() {
    let (d, sent, _) = connect(&ram());
    d.memory_request(0x9000_0ffc, Access::Write(&[1; 8]));
    assert_eq!(
        received(&sent, 2),
        [
            Request::write(0x9000_0ffc, &[1; 4]),
            Request::write(0x9000_1000, &[1; 4]),
        ]
    );
}

#[test]
fn device_writes_reach_memory_and_interrupt() {
    let ram = ram();
    let (d, sent, msis) = connect(&ram);
    d.memory_request(KICK, Access::Write(&[0; 4]));
    sent.recv().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while msis.lock().unwrap().is_empty() {
        assert!(Instant::now() < deadline, "no MSI");
        std::thread::yield_now();
    }
    assert_eq!(*msis.lock().unwrap(), [(*MSI.start(), 7)]);
    assert_eq!(ram.read_obj::<u32>(GuestAddress(DMA)).unwrap(), DATA);
    reset(&d);
}

#[test]
fn enabled_vfs_are_requesters_of_their_own() {
    let (d, _sent, _) = connect(&ram());
    let functions = |d: &LinkDevice| {
        let mut out = Vec::new();
        d.requesters(EP, &mut out);
        out.iter().map(|(at, _)| at.devfn).collect::<Vec<_>>()
    };
    assert_eq!(functions(&d), [0]);
    let pf = function(0);
    let ctrl = 0x100 + sriov::CTRL;
    assert!(d.config_request(pf, ctrl, Access::Write(&sriov::VF_ENABLE.to_le_bytes())));
    assert_eq!(functions(&d), [0, 1, 2]);
    let mut out = Vec::new();
    d.requesters(EP, &mut out);
    assert!(!Arc::ptr_eq(&out[1].1, &out[2].1), "VFs translate apart");
    reset(&d);
    assert_eq!(functions(&d), [0], "reset disables the VFs");
}

#[test]
fn a_pf_is_a_requester_once_the_guest_finds_it() {
    let (d, _sent, _) = connect(&ram());
    let functions = |d: &LinkDevice| {
        let mut out = Vec::new();
        d.requesters(EP, &mut out);
        out.iter().map(|(at, _)| at.devfn).collect::<Vec<_>>()
    };
    let mut id = [0; 4];
    assert!(d.config_request(function(3), spec::ID, Access::Read(&mut id)));
    assert_eq!(functions(&d), [0, 3]);
    let ctrl = 0x100 + sriov::CTRL;
    let enable = sriov::VF_ENABLE.to_le_bytes();
    assert!(d.config_request(function(3), ctrl, Access::Write(&enable)));
    assert_eq!(functions(&d), [0, 1, 2, 3, 4, 5], "each PF's VFs follow it");
    reset(&d);
    assert_eq!(functions(&d), [0, 3], "reset keeps the PFs");
}

/// A link to `addr`, and what it signals.
fn watched(addr: Addr) -> (Arc<LinkDevice>, Receiver<Event>) {
    let (tx, events) = mpsc::channel();
    let (msi_sender, _) = recording_msi_sender();
    let send = Box::new(move |e| tx.send(e).unwrap());
    let routing = Arc::default();
    let d = LinkDevice::connect(addr, msi_sender, &ram().into(), MSI, routing, send).unwrap();
    (d, events)
}

#[test]
fn a_device_that_closes_its_link_is_gone() {
    let (addr, sock) = socket();
    let listener = addr.listen().unwrap();
    std::thread::spawn(move || {
        drop(listener.accept().unwrap());
        drop(std::fs::remove_file(sock));
    });
    let (d, events) = watched(addr);
    let event = events.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(matches!(event, Event::Gone));
    assert!(d.is_closed());
}

#[test]
fn a_link_the_port_closes_is_not_a_removal() {
    let (d, events) = watched(device().0);
    assert!(!d.is_closed());
    drop(d);
    assert!(events.recv_timeout(Duration::from_millis(200)).is_err());
}

#[test]
fn device_tlb_invalidations_wait_for_the_device() {
    let (d, sent, _) = connect(&ram());
    let mut out = Vec::new();
    d.requesters(EP, &mut out);
    for _ in 0..2 {
        out[0]
            .1
            .invalidate_device_tlb(EP, 0x10_0000, 0x2000)
            .unwrap();
    }
    let invalidate = Request::Invalidate {
        device: EP,
        itag: 0,
        addr: 0x10_0000,
        size: 0x2000,
    };
    assert_eq!(received(&sent, 2), [invalidate.clone(), invalidate]);
}

/// Tables with one mapping, for a function that may use ATS.
#[derive(Debug)]
struct Ats(Mapping);

impl Walker for Ats {
    fn walk(&self, range: &Range<u64>) -> Translations {
        let Self(m) = self;
        let found = m.iova < range.end && range.start < m.iova + m.len;
        Translations::Mappings(found.then_some(*m).into_iter().collect())
    }

    fn ats(&self) -> bool {
        true
    }
}

/// The link is up before the device is in the hierarchy.
#[test]
fn a_device_reaches_nothing_before_it_is_in_the_hierarchy() {
    let mut up = router(&ram(), BTreeMap::new());
    for addr in [DMA, *MSI.start()] {
        let write = DeviceRequest::Write {
            requester: EP,
            addr,
            data: vec![1; 4],
            translated: false,
        };
        let route = up.route(&write);
        assert!(matches!(
            route,
            Route::Rejected(CplStatus::UnsupportedRequest)
        ));
    }
}

/// What the requests of a device yet to be made reach.
fn router(ram: &GuestMemoryMmap, functions: BTreeMap<u8, dma::Memory>) -> Router {
    Router {
        device: Arc::default(),
        routing: Arc::default(),
        functions: Arc::new(RwLock::new(functions)),
        translated: dma::memory(ram),
        ram: ram.clone(),
        msi_sender: recording_msi_sender().0,
        msi: MSI,
        errors: Arc::default(),
        events: Box::new(|_| ()),
        serving: Arc::default(),
        in_flight: None,
        max_payload: 128,
    }
}

#[test]
fn translations_come_from_the_functions_mappings() {
    let ram = ram();
    ram.write_obj(DATA, GuestAddress(0x5000)).unwrap();
    let mem = dma::memory(&ram);
    let requester = Arc::clone(mem.iommu());
    let mapping = Mapping {
        iova: 0x10_0000,
        len: 0x2000,
        gpa: 0x4000,
        perm: Permissions::Read,
    };
    requester.set([mapping]);
    let mut up = router(&ram, BTreeMap::from([(0, mem)]));
    let mut b = [0; 4];
    assert_eq!(up.translate(EP, 0x10_1000, true), None, "no ATS");
    assert!(!up.read_translated(EP, 0x5000, &mut b));

    requester.follow(Box::new(Ats(mapping)));
    let page = Translation {
        addr: 0x5000,
        size: 0x1000,
        read: true,
        write: false,
        untranslated_only: false,
    };
    assert_eq!(up.translate(EP, 0x10_1234, true), Some(page));
    assert_eq!(up.translate(EP, 0x10_2000, false), Some(Translation::NONE));
    assert_eq!(up.translate(Bdf::new(1, 0, 1), 0x10_1000, false), None);
    assert!(up.read_translated(EP, 0x5000, &mut b));
    assert_eq!(u32::from_le_bytes(b), DATA);
    up.write_translated(EP, 0x5000, &[1; 4]);
    assert_eq!(
        ram.read_obj::<u32>(GuestAddress(0x5000)).unwrap(),
        0x0101_0101
    );
}

/// A device that sends what the test gives it, and passes on what it
/// receives; it completes a read with `DATA`.
fn peer() -> (Addr, mpsc::Sender<Vec<u32>>, Receiver<Vec<u32>>) {
    let (addr, sock) = socket();
    let listener = addr.listen().unwrap();
    let (to_send, send) = mpsc::channel::<Vec<u32>>();
    let (got, received) = mpsc::channel();
    std::thread::spawn(move || {
        let mut link = listener.accept().unwrap();
        drop(std::fs::remove_file(&sock));
        let mut tx = link.try_clone().unwrap();
        std::thread::spawn(move || {
            for tlp in send {
                Message::Tlp(tlp).write(&mut tx).unwrap();
            }
        });
        let mut tx = link.try_clone().unwrap();
        while let Ok(Some(m)) = Message::read(&mut link) {
            let Message::Tlp(tlp) = m else {
                Message::Reset.write(&mut tx).unwrap();
                continue;
            };
            if let Ok((Request::MemRd { addr, .. }, requester, tag)) = Request::decode(&tlp) {
                let data = DATA.to_le_bytes();
                for cpl in tlp::read_completions(EP, requester, tag, addr, &data, 128) {
                    Message::Tlp(cpl).write(&mut tx).unwrap();
                }
            }
            got.send(tlp).unwrap();
        }
    });
    (addr, to_send, received)
}

const A: Bdf = Bdf::new(2, 0, 0);
const B_BAR: u64 = 0xc010_0000;
const WAIT: Duration = Duration::from_secs(5);

/// Devices A and B, on links below one switch.
struct Peers {
    routing: Arc<Current>,
    a: Arc<LinkDevice>,
    b: Arc<LinkDevice>,
    /// What A sends up its link.
    a_send: mpsc::Sender<Vec<u32>>,
    /// What comes down A's link, and B's.
    a_got: Receiver<Vec<u32>>,
    b_got: Receiver<Vec<u32>>,
    /// What both links signal.
    events: Receiver<Event>,
}

impl Peers {
    fn new(ram: &GuestMemoryMmap) -> Self {
        let ((a_addr, a_send, a_got), (b_addr, _, b_got)) = (peer(), peer());
        let routing = Arc::<Current>::default();
        let (tx, events) = mpsc::channel();
        let connect = |addr| {
            let (msi_sender, _) = recording_msi_sender();
            let routing = Arc::clone(&routing);
            let tx = tx.clone();
            let send = Box::new(move |e| tx.send(e).unwrap());
            LinkDevice::connect(addr, msi_sender, &ram.into(), MSI, routing, send).unwrap()
        };
        let (a, b) = (connect(a_addr), connect(b_addr));
        Self {
            routing,
            a,
            b,
            a_send,
            a_got,
            b_got,
            events,
        }
    }

    /// Routes as if the switch's ports had `acs` on, and the root port an
    /// IOMMU if `iommu`.
    fn route(&self, acs: u32, iommu: bool) {
        let port = |id: &str, bus, window: RangeInclusive<u64>, d: &Arc<LinkDevice>| Node::Port {
            id: id.to_owned(),
            bridge: Bridge {
                windows: vec![window],
                buses: Some(bus..=bus),
                bus_master: true,
                ari: false,
                max_payload: 128,
            },
            acs,
            iommu: false,
            below: Some(Box::new(Node::Link(Arc::<LinkDevice>::clone(d)))),
            unlinked: None,
            errors: Arc::default(),
        };
        let switch = Node::Switch {
            upstream: Bridge {
                windows: vec![0xc000_0000..=0xc01f_ffff],
                buses: Some(1..=3),
                bus_master: true,
                ari: false,
                max_payload: 128,
            },
            ports: vec![
                port("sw0.0", 2, 0xc000_0000..=0xc00f_ffff, &self.a),
                port("sw0.1", 3, B_BAR..=0xc01f_ffff, &self.b),
            ],
        };
        let mut root = root_port(0..=3, vec![0xc000_0000..=0xc01f_ffff], switch);
        if let Node::Port { iommu: i, .. } = &mut root {
            *i = iommu;
        }
        self.routing.set(Routing::new(vec![root]));
    }

    /// Sends `req` up A's link.
    fn send(&self, req: &DeviceRequest) {
        self.a_send.send(req.encode()).unwrap();
    }

    /// The request that reaches B.
    fn at_b(&self) -> DeviceRequest {
        DeviceRequest::decode(&self.b_got.recv_timeout(WAIT).unwrap()).unwrap()
    }

    /// The completion that reaches A.
    fn at_a(&self) -> Completion {
        Completion::decode(&self.a_got.recv_timeout(WAIT).unwrap()).unwrap()
    }
}

/// A write of `data` from A at `addr`, `translated` or not.
fn write(addr: u64, data: u8, translated: bool) -> DeviceRequest {
    DeviceRequest::Write {
        requester: A,
        addr,
        data: vec![data; 4],
        translated,
    }
}

#[test]
fn a_switch_routes_requests_between_peers_and_completions_back() {
    let p = Peers::new(&ram());
    p.route(0, false);
    p.send(&write(B_BAR + 0x10, 1, false));
    assert_eq!(p.at_b(), write(B_BAR + 0x10, 1, false));

    let read = DeviceRequest::Read {
        requester: A,
        tag: 5,
        addr: B_BAR,
        len: 4,
        translated: false,
    };
    p.send(&read);
    assert_eq!(p.at_b(), read);
    let cpl = p.at_a();
    assert_eq!((cpl.requester, cpl.tag, cpl.data), (A, 5, vec![DATA]));
}

#[test]
fn the_root_port_completes_reads_by_its_payload_size() {
    let ram = ram();
    let data: Vec<u8> = (0..1024_u32).map(|n| (n / 4) as u8).collect();
    ram.write_slice(&data, GuestAddress(DMA)).unwrap();
    let p = Peers::new(&ram);
    p.a.requesters(A, &mut Vec::new());
    for max_payload in [128, 512] {
        let mut root = root_port(
            0..=3,
            Vec::new(),
            Node::Link(Arc::<LinkDevice>::clone(&p.a)),
        );
        if let Node::Port { bridge, .. } = &mut root {
            bridge.max_payload = max_payload;
        }
        p.routing.set(Routing::new(vec![root]));
        p.send(&DeviceRequest::Read {
            requester: A,
            tag: 5,
            addr: DMA,
            len: data.len(),
            translated: false,
        });
        let mut got = Vec::new();
        while got.len() < data.len() {
            let cpl = p.at_a();
            assert_eq!(cpl.data.len() * 4, max_payload);
            got.extend(cpl.data.iter().flat_map(|d| d.to_le_bytes()));
        }
        assert_eq!(got, data);
    }
}

#[test]
fn redirected_requests_reach_peers_through_the_root_complex() {
    let p = Peers::new(&ram());
    p.route(acs::P2P_REQUEST_REDIRECT, true);
    let mut requesters = Vec::new();
    p.a.requesters(A, &mut requesters);
    let mapping = Mapping {
        iova: 0x10_0000,
        len: 0x1000,
        gpa: B_BAR,
        perm: Permissions::ReadWrite,
    };
    requesters[0].1.set([mapping]);
    p.send(&write(0x10_0020, 5, false));
    assert_eq!(
        p.at_b(),
        write(B_BAR + 0x20, 5, false),
        "translated by the IOMMU"
    );

    // Translated already: on untranslated, if A may use ATS.
    p.send(&write(B_BAR + 0x30, 6, true));
    let none = p.b_got.recv_timeout(Duration::from_millis(200));
    assert!(none.is_err(), "a translated request without ATS");
    requesters[0].1.follow(Box::new(Ats(mapping)));
    p.send(&write(B_BAR + 0x30, 6, true));
    assert_eq!(p.at_b(), write(B_BAR + 0x30, 6, false));

    // Direct Translated P2P: straight across the switch, as it was sent.
    p.route(acs::P2P_REQUEST_REDIRECT | acs::DIRECT_TRANSLATED_P2P, true);
    p.send(&write(B_BAR + 0x40, 7, true));
    assert_eq!(p.at_b(), write(B_BAR + 0x40, 7, true));
}

#[test]
fn the_port_an_acs_violation_came_in_on_completes_it_with_ca() {
    let p = Peers::new(&ram());
    p.route(acs::SOURCE_VALIDATION, false);
    let spoofed = Bdf::new(3, 0, 0);
    let read = DeviceRequest::Read {
        requester: spoofed,
        tag: 7,
        addr: B_BAR,
        len: 4,
        translated: false,
    };
    p.send(&read);
    let cpl = p.at_a();
    let ca = CplStatus::CompleterAbort;
    assert_eq!((cpl.requester, cpl.tag, cpl.status), (spoofed, 7, ca));
    let mut header = [0; 4];
    header[..3].copy_from_slice(&read.encode()[..3]);
    let violation = AcsViolation {
        port: "sw0.0".to_owned(),
        header,
        completed: true,
    };
    let Ok(Event::AcsViolation(got)) = p.events.recv_timeout(WAIT) else {
        panic!("no ACS Violation");
    };
    assert_eq!(got, violation);

    p.send(&DeviceRequest::Write {
        requester: spoofed,
        addr: B_BAR,
        data: vec![0; 4],
        translated: false,
    });
    let Ok(Event::AcsViolation(got)) = p.events.recv_timeout(WAIT) else {
        panic!("no ACS Violation");
    };
    assert!(!got.completed, "a posted request");
    assert!(p.b_got.recv_timeout(Duration::from_millis(200)).is_err());
    assert!(p.a_got.recv_timeout(Duration::from_millis(200)).is_err());
}

#[test]
fn an_unsupported_non_posted_request_completes_with_ur() {
    let p = Peers::new(&ram());
    p.route(0, false);
    let id = u32::from(A.id()) << 16;
    // A FetchAdd of 4 bytes at DMA.
    let fetch_add = vec![0x4c00_0001, id | 9 << 8 | 0xf, DMA as u32, 1];
    p.a_send.send(fetch_add).unwrap();
    let cpl = p.at_a();
    let ur = CplStatus::UnsupportedRequest;
    assert_eq!((cpl.requester, cpl.tag, cpl.status), (A, 9, ur));
}

#[test]
fn a_read_of_no_bytes_flushes_and_one_of_some_gets_them() {
    let ram = ram();
    ram.write_obj(DATA, GuestAddress(DMA)).unwrap();
    let p = Peers::new(&ram);
    p.route(0, false);
    let read = |addr, len| DeviceRequest::Read {
        requester: A,
        tag: 3,
        addr,
        len,
        translated: false,
    };
    p.send(&read(DMA, 0));
    let cpl = p.at_a();
    assert_eq!((cpl.status, cpl.byte_count), (CplStatus::Success, 1));
    assert_eq!(cpl.data.len(), 1, "a DW of no meaning");
    p.send(&read(DMA + 1, 2));
    let cpl = p.at_a();
    assert_eq!((cpl.byte_count, cpl.lower_addr), (2, 1));
    let want = DATA.to_le_bytes();
    assert_eq!(cpl.bytes(DMA + 1, 2).unwrap(), want[1..3]);
}

#[test]
fn error_messages_wait_to_be_routed() {
    let p = Peers::new(&ram());
    p.route(0, false);
    let severity = Severity::NonFatal;
    p.send(&DeviceRequest::Error {
        requester: A,
        severity,
    });
    let event = p.events.recv_timeout(WAIT).unwrap();
    assert!(matches!(event, Event::Error));
    let mut out = Vec::new();
    p.a.take_errors(&mut out);
    let message = ErrorMessage {
        severity,
        source: A,
    };
    assert_eq!(out, [message]);
    p.a.take_errors(&mut out);
    assert_eq!(out.len(), 1, "routed once");
}

#[test]
fn a_poisoned_write_goes_no_further_than_the_port() {
    let ram = ram();
    let p = Peers::new(&ram);
    p.route(0, false);
    for addr in [DMA, B_BAR] {
        let mut poisoned = write(addr, 1, false).encode();
        poisoned[0] |= 1 << 14;
        p.a_send.send(poisoned.clone()).unwrap();
        let Ok(Event::Poisoned { port, header }) = p.events.recv_timeout(WAIT) else {
            panic!("no poisoned TLP");
        };
        assert_eq!(port, "sw0.0");
        assert_eq!(header, tlp::header(&poisoned));
    }
    assert_eq!(ram.read_obj::<u32>(GuestAddress(DMA)).unwrap(), 0);
    assert!(p.b_got.recv_timeout(Duration::from_millis(200)).is_err());
}

/// A device that completes a read with poisoned data.
#[test]
fn poisoned_read_data_is_not_used() {
    let (addr, sock) = socket();
    let listener = addr.listen().unwrap();
    std::thread::spawn(move || {
        let mut link = listener.accept().unwrap();
        drop(std::fs::remove_file(&sock));
        while let Ok(Some(Message::Tlp(tlp))) = Message::read(&mut link) {
            let (_, requester, tag) = Request::decode(&tlp).unwrap();
            let cpl = Completion {
                byte_count: 4,
                requester,
                tag,
                poisoned: true,
                data: vec![DATA],
                ..Completion::default()
            };
            Message::Tlp(cpl.encode()).write(&mut link).unwrap();
        }
    });
    let d = link_device(addr, &ram(), recording_msi_sender().0);
    let mut b = [0; 4];
    d.memory_request(0x9000_0000, Access::Read(&mut b));
    assert_eq!(b, [0xff; 4]);
}
