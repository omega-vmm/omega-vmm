use super::*;
use pcie_link::{Addr, Message};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::time::Instant;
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

/// What memory the root gave a function, or took from it.
#[derive(Debug, PartialEq, Eq)]
enum Shared {
    Map(u8, u64, u64),
    Unmap(u8, u64, u64),
}

/// A device that completes each non-posted request, a read with `DATA` or
/// what `cfg_value` gives, and passes on every request it gets, and every
/// `Map` and `Unmap`.
fn device() -> (Addr, Receiver<Request>, Receiver<Shared>) {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let sock = std::env::temp_dir().join(format!("vmm-tlp-{}-{n}.sock", std::process::id()));
    let addr = Addr::Unix(sock.clone());
    let listener = addr.listen().unwrap();
    let (tx, rx) = mpsc::channel();
    let (shared, rx_shared) = mpsc::channel();
    std::thread::spawn(move || {
        let mut link = listener.accept().unwrap();
        drop(std::fs::remove_file(&sock));
        while let Ok(Some(m)) = Message::read(&mut link) {
            let tlp = match m {
                Message::Tlp(tlp) => tlp,
                Message::Map(m) => {
                    drop(shared.send(Shared::Map(m.function, m.iova, m.len)));
                    continue;
                }
                m @ (Message::Reset | Message::Unmap(_)) => {
                    if let Message::Unmap(u) = &m {
                        drop(shared.send(Shared::Unmap(u.function, u.iova, u.len)));
                    }
                    m.write(&mut link).unwrap();
                    continue;
                }
            };
            let (req, requester, tag) = Request::decode(&tlp).unwrap();
            let data = match req {
                Request::CfgRd { reg, .. } => Some(cfg_value(reg)),
                Request::MemRd { .. } => Some(DATA),
                Request::CfgWr { .. } => None,
                Request::MemWr { addr, .. } => {
                    if addr == KICK {
                        for (addr, data) in [(DMA, DATA), (*MSI.start(), 7)] {
                            let w = Request::MemWr {
                                addr,
                                be: 0xf,
                                data,
                            };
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
    (addr, rx, rx_shared)
}

fn ram() -> GuestMemoryMmap {
    GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x10000)]).unwrap()
}

fn connect(ram: &GuestMemoryMmap) -> (TlpDevice, Receiver<Request>, vmm_pci::Msis) {
    let (addr, sent, _) = device();
    let (irq, msis) = recording_irq();
    let d = TlpDevice::connect(Tlp { addr }, irq, ram, MSI).unwrap();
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
fn memory_requests_are_a_dw_each() {
    let (mut d, sent, _) = connect(&ram());
    let mut q = [0; 8];
    assert!(d.memory_request(0x9000_0000, Access::Read(&mut q)));
    assert_eq!(
        u64::from_le_bytes(q),
        u64::from(DATA) << 32 | u64::from(DATA)
    );
    assert!(d.memory_request(0x9000_0003, Access::Write(&[1, 2])));
    assert_eq!(
        received(&sent, 4),
        [
            Request::MemRd {
                addr: 0x9000_0000,
                be: 0xf
            },
            Request::MemRd {
                addr: 0x9000_0004,
                be: 0xf
            },
            Request::MemWr {
                addr: 0x9000_0000,
                be: 0b1000,
                data: 0x0100_0000
            },
            Request::MemWr {
                addr: 0x9000_0004,
                be: 0b0001,
                data: 2
            },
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
    let functions = |d: &TlpDevice| {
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

#[test]
fn guest_memory_goes_down_a_unix_link() {
    let ram = dma::ram(std::slice::from_ref(&(0..0x1_0000))).unwrap();
    let (addr, _sent, shares) = device();
    let (irq, _) = recording_irq();
    let d = TlpDevice::connect(Tlp { addr }, irq, &ram, MSI).unwrap();
    assert_eq!(
        shares.recv().unwrap(),
        Shared::Map(0, 0, 0x1_0000),
        "all of RAM"
    );
    let mut out = Vec::new();
    d.requesters(EP, &mut out);
    out[0].1.set([]);
    assert_eq!(shares.recv().unwrap(), Shared::Unmap(0, 0, 0x1_0000));
}
