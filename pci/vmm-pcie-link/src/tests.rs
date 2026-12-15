use super::*;
use pcie_link::{Addr, Message, ROOT};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::time::Instant;
use vmm_pci::dma::Mapping;
use vmm_pci::recording_irq;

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
                    for cpl in tlp::read_completions(EP, requester, tag, addr, &data) {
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
    let sock = std::env::temp_dir().join(format!("vmm-pcie-link-{}-{n}.sock", std::process::id()));
    (Addr::Unix(sock.clone()), sock)
}

fn ram() -> GuestMemoryMmap {
    GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x10000)]).unwrap()
}

fn connect(ram: &GuestMemoryMmap) -> (LinkDevice, Receiver<Request>, vmm_pci::Msis) {
    let (addr, sent) = device();
    let (irq, msis) = recording_irq();
    let d = LinkDevice::connect(PcieLink { addr }, irq, ram, MSI, Box::new(|| ())).unwrap();
    (d, sent, msis)
}

fn received(sent: &Receiver<Request>, n: usize) -> Vec<Request> {
    (0..n).map(|_| sent.recv().unwrap()).collect()
}

#[test]
fn configuration_requests_name_the_function_and_lanes() {
    let (mut d, sent, _) = connect(&ram());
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
    let (mut d, sent, _) = connect(&ram());
    let mut q = [0; 8];
    assert!(d.memory_request(0x9000_0000, Access::Read(&mut q)));
    assert_eq!(
        u64::from_le_bytes(q),
        u64::from(DATA + 1) << 32 | u64::from(DATA)
    );
    assert!(d.memory_request(0x9000_0003, Access::Write(&[1, 2])));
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
    let (mut d, sent, _) = connect(&ram());
    let mut b = [0; 6];
    assert!(d.memory_request(0x9000_003e, Access::Read(&mut b)));
    let want = [DATA.to_le_bytes(), (DATA + 1).to_le_bytes()].concat();
    assert_eq!(b, want[2..]);
    assert_eq!(received(&sent, 1), [Request::read(0x9000_003e, 6)]);
}

#[test]
fn an_access_across_a_page_is_a_request_on_each_side() {
    let (mut d, sent, _) = connect(&ram());
    assert!(d.memory_request(0x9000_0ffc, Access::Write(&[1; 8])));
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
    let (mut d, sent, msis) = connect(&ram);
    assert!(d.memory_request(KICK, Access::Write(&[0; 4])));
    sent.recv().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while msis.lock().unwrap().is_empty() {
        assert!(Instant::now() < deadline, "no MSI");
        std::thread::yield_now();
    }
    assert_eq!(*msis.lock().unwrap(), [(*MSI.start(), 7)]);
    assert_eq!(ram.read_obj::<u32>(GuestAddress(DMA)).unwrap(), DATA);
    d.reset();
}

#[test]
fn enabled_vfs_are_requesters_of_their_own() {
    let (mut d, _sent, _) = connect(&ram());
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
    d.reset();
    assert_eq!(functions(&d), [0], "reset disables the VFs");
}

/// A link to `addr` that signals when it is gone.
fn watched(addr: Addr) -> (LinkDevice, Receiver<()>) {
    let (tx, gone) = mpsc::channel();
    let (irq, _) = recording_irq();
    let on_gone = Box::new(move || tx.send(()).unwrap());
    let d = LinkDevice::connect(PcieLink { addr }, irq, &ram(), MSI, on_gone).unwrap();
    (d, gone)
}

#[test]
fn a_device_that_closes_its_link_is_gone() {
    let (addr, sock) = socket();
    let listener = addr.listen().unwrap();
    std::thread::spawn(move || {
        drop(listener.accept().unwrap());
        drop(std::fs::remove_file(sock));
    });
    let (d, gone) = watched(addr);
    gone.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(!d.present());
}

#[test]
fn a_link_the_port_closes_is_not_a_removal() {
    let (d, gone) = watched(device().0);
    assert!(d.present());
    drop(d);
    assert!(gone.recv_timeout(Duration::from_millis(200)).is_err());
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

#[test]
fn translations_come_from_the_functions_mappings() {
    let ram = ram();
    ram.write_obj(DATA, GuestAddress(0x5000)).unwrap();
    let mem = dma::memory(&ram);
    let requester = Arc::clone(mem.iommu());
    requester.set([Mapping {
        iova: 0x10_0000,
        len: 0x2000,
        gpa: 0x4000,
        perm: Permissions::Read,
    }]);
    let (irq, _) = recording_irq();
    let mut up = Upward {
        functions: Arc::new(Functions(RwLock::new(BTreeMap::from([(0, mem)])))),
        ram: ram.clone(),
        irq,
        msi: MSI,
        gone: Box::new(|| ()),
    };
    let mut b = [0; 4];
    assert_eq!(up.translate(EP, 0x10_1000, true), None, "no ATS");
    assert!(!up.read_translated(EP, 0x5000, &mut b));

    requester.set_ats(true);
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
