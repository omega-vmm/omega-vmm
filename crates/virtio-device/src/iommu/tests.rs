mod model;

use super::*;
use pci::dma::{self, Mapper};
use std::sync::atomic::{AtomicBool, Ordering};
use vm_memory::{Bytes, FileOffset, GuestAddress, GuestMemoryMmap};

const EP: u32 = 0x0100;
const EP2: u32 = 0x0200;
const RAM: u64 = 0x10_0000;
const IOVA: u64 = 0x8000_0000;
const MAPPINGS: usize = 8;
const MSI: RangeInclusive<u64> = 0xfee0_0000..=0xfeef_ffff;

/// An IOMMU with two endpoints, 01:00.0 and 02:00.0; RAM, and the first
/// endpoint's view of it.
fn setup() -> (Iommu, GuestMemoryMmap, dma::Memory) {
    let ram = guest_ram::shared(std::slice::from_ref(&(0..RAM))).unwrap();
    let ep = dma::memory(&ram);
    let ep2 = dma::memory(&ram);
    let iommu = Iommu::new(Arc::new(Endpoints::new(MSI, MAPPINGS)));
    iommu.0.sync(vec![
        (Bdf::from_id(EP as u16), Arc::clone(ep.iommu())),
        (Bdf::from_id(EP2 as u16), Arc::clone(ep2.iommu())),
    ]);
    (iommu, ram, ep)
}

fn status(iommu: &Iommu, req: &[u8]) -> u8 {
    iommu.0.request(req, TAIL_LEN).unwrap()[0]
}

fn attach(domain: u32, ep: u32, flags: u32) -> Vec<u8> {
    let mut r = vec![T_ATTACH, 0, 0, 0];
    for v in [domain, ep, flags, 0] {
        r.extend(v.to_le_bytes());
    }
    r
}

fn detach(domain: u32, ep: u32) -> Vec<u8> {
    let mut r = vec![T_DETACH, 0, 0, 0];
    r.extend(domain.to_le_bytes());
    r.extend(ep.to_le_bytes());
    r.extend([0; 8]);
    r
}

/// `virt` is the first and last address.
fn map(domain: u32, virt: (u64, u64), phys: u64, flags: u32) -> Vec<u8> {
    let mut r = vec![T_MAP, 0, 0, 0];
    r.extend(domain.to_le_bytes());
    for v in [virt.0, virt.1, phys] {
        r.extend(v.to_le_bytes());
    }
    r.extend(flags.to_le_bytes());
    r
}

fn unmap(domain: u32, virt: (u64, u64)) -> Vec<u8> {
    let mut r = vec![T_UNMAP, 0, 0, 0];
    r.extend(domain.to_le_bytes());
    for v in [virt.0, virt.1] {
        r.extend(v.to_le_bytes());
    }
    r.extend([0; 4]);
    r
}

fn probe(ep: u32) -> Vec<u8> {
    let mut r = vec![T_PROBE, 0, 0, 0];
    r.extend(ep.to_le_bytes());
    r.extend([0; 64]);
    r
}

const RW: u32 = MAP_F_READ | MAP_F_WRITE;

fn reaches(mem: &dma::Memory, at: u64) -> bool {
    mem.read_obj::<u8>(GuestAddress(at)).is_ok()
}

/// 5.13.4
#[test]
fn configuration() {
    let (iommu, ..) = setup();
    let mut c = [0; config::LEN];
    iommu.read_config(0, &mut c);
    let u64_at = |at: usize| u64::from_le_bytes(c[at..at + 8].try_into().unwrap());
    assert_eq!(c.len(), config::LEN);
    assert_eq!(u64_at(config::PAGE_SIZE_MASK), !0xfff, "4 KiB pages and up");
    assert_eq!(u64_at(config::INPUT_RANGE + 8), (1 << 48) - 1);
    assert_eq!(c[config::PROBE_SIZE], PROBE_SIZE as u8);
    assert_eq!(c[config::BYPASS], 1);
}

/// 5.13.5: an endpoint bypasses until attached, reaches only its domain's
/// mappings while attached, and bypasses again once detached.
#[test]
fn attached_endpoints_reach_their_mappings() {
    let (iommu, ram, ep) = setup();
    ram.write_obj(0x5a_u8, GuestAddress(0x3000)).unwrap();
    assert!(reaches(&ep, 0x3000), "bypass");
    assert_eq!(status(&iommu, &attach(1, EP, 0)), S_OK);
    assert!(!reaches(&ep, 0x3000), "a new domain maps nothing");
    assert_eq!(
        status(&iommu, &map(1, (IOVA, IOVA + 0x1fff), 0x2000, RW)),
        S_OK
    );
    assert_eq!(
        ep.read_obj::<u8>(GuestAddress(IOVA + 0x1000)).unwrap(),
        0x5a
    );
    assert_eq!(status(&iommu, &unmap(1, (IOVA, IOVA + 0x1fff))), S_OK);
    assert!(!reaches(&ep, IOVA));
    assert_eq!(status(&iommu, &detach(1, EP)), S_OK);
    assert!(reaches(&ep, 0x3000));
}

/// 5.13.6.3: a domain's mappings reach an endpoint attached later, and a
/// bypass domain lets its endpoints bypass.
#[test]
fn domains_are_shared() {
    let (iommu, _, ep) = setup();
    assert_eq!(status(&iommu, &attach(1, EP2, 0)), S_OK);
    assert_eq!(
        status(&iommu, &map(1, (IOVA, IOVA + 0xfff), 0, MAP_F_READ)),
        S_OK
    );
    assert_eq!(status(&iommu, &attach(1, EP, 0)), S_OK);
    assert!(reaches(&ep, IOVA));
    assert!(ep.write_obj(0_u8, GuestAddress(IOVA)).is_err(), "read only");
    assert_eq!(status(&iommu, &attach(1, EP, 0)), S_OK, "again");

    assert_eq!(status(&iommu, &attach(2, EP, ATTACH_F_BYPASS)), S_OK);
    assert!(reaches(&ep, 0x1000), "moved to a bypass domain");
    assert_eq!(status(&iommu, &attach(2, EP2, 0)), S_INVAL, "mixed");
    assert_eq!(status(&iommu, &map(2, (0, 0xfff), 0, RW)), S_INVAL);
    assert_eq!(status(&iommu, &unmap(2, (0, 0xfff))), S_INVAL);
}

/// 5.13.6.4: a domain ceases to exist once its last endpoint leaves.
#[test]
fn an_empty_domain_is_gone() {
    let (iommu, ..) = setup();
    assert_eq!(status(&iommu, &attach(1, EP, 0)), S_OK);
    assert_eq!(status(&iommu, &map(1, (0, 0xfff), 0, RW)), S_OK);
    assert_eq!(status(&iommu, &detach(2, EP)), S_INVAL, "not its domain");
    assert_eq!(status(&iommu, &detach(1, EP2)), S_INVAL);
    assert_eq!(status(&iommu, &detach(1, 0x300)), S_NOENT);
    assert_eq!(status(&iommu, &detach(1, EP)), S_OK);
    assert_eq!(status(&iommu, &map(1, (0, 0xfff), 0, RW)), S_NOENT);
}

#[test]
fn attach_checks() {
    let (iommu, ..) = setup();
    assert_eq!(status(&iommu, &attach(1, 0x300, 0)), S_NOENT);
    assert_eq!(status(&iommu, &attach(1, EP, 2)), S_INVAL, "unknown flag");
    let mut reserved = attach(1, EP, 0);
    reserved[16] = 1;
    assert_eq!(status(&iommu, &reserved), S_INVAL);
    assert_eq!(status(&iommu, &attach(1, EP, 0)), S_OK);
}

/// 5.13.6.5
#[test]
fn map_checks() {
    let (iommu, ..) = setup();
    assert_eq!(status(&iommu, &map(1, (0, 0xfff), 0, RW)), S_NOENT);
    assert_eq!(status(&iommu, &attach(1, EP, 0)), S_OK);
    let s = |virt, phys, flags| status(&iommu, &map(1, virt, phys, flags));
    assert_eq!(s((0x800, 0x17ff), 0, RW), S_RANGE);
    assert_eq!(s((0, 0x7ff), 0, RW), S_RANGE);
    assert_eq!(s((0, 0xfff), 0x800, RW), S_RANGE);
    assert_eq!(
        s((1 << 48, (1 << 48) + 0xfff), 0, RW),
        S_RANGE,
        "past the input range"
    );
    assert_eq!(s((0x1000, 0xfff), 0, RW), S_INVAL);
    assert_eq!(s((0, 0xfff), 0, MAP_F_MMIO << 1), S_INVAL, "no such flag");
    assert_eq!(s((0xfee0_0000, 0xfee0_0fff), 0, RW), S_INVAL, "MSIs");
    assert_eq!(s((0x1000, 0x2fff), 0, RW), S_OK);
    assert_eq!(s((0, 0x1fff), 0, RW), S_INVAL, "overlaps");
    assert_eq!(s((0x2000, 0x2fff), 0, RW), S_INVAL);
    assert_eq!(s((0x3000, 0x3fff), 0, 0), S_OK, "no access");
    assert_eq!(s((0x4000, 0x4fff), 0xc000_0000, RW | MAP_F_MMIO), S_OK);
}

/// 5.13.6.6
#[test]
fn unmap_removes_whole_mappings() {
    let (iommu, _, ep) = setup();
    assert_eq!(status(&iommu, &unmap(1, (0, 0xfff))), S_NOENT);
    assert_eq!(status(&iommu, &attach(1, EP, 0)), S_OK);
    for at in [0x1000, 0x2000, 0x4000] {
        assert_eq!(status(&iommu, &map(1, (at, at + 0xfff), at, RW)), S_OK);
    }
    assert_eq!(
        status(&iommu, &unmap(1, (0x1800, 0x2fff))),
        S_RANGE,
        "splits"
    );
    assert_eq!(status(&iommu, &unmap(1, (0x1000, 0x27ff))), S_RANGE);
    assert!(reaches(&ep, 0x1000), "nothing removed");
    assert_eq!(
        status(&iommu, &unmap(1, (0x8000, 0x8fff))),
        S_OK,
        "nothing there"
    );
    assert_eq!(status(&iommu, &unmap(1, (0, 0x2fff))), S_OK);
    assert!(!reaches(&ep, 0x1000) && !reaches(&ep, 0x2000));
    assert!(reaches(&ep, 0x4000));
    assert_eq!(status(&iommu, &unmap(1, (0x2000, 0x1000))), S_INVAL);
}

/// 5.13.6.8
#[test]
fn probe_reports_the_msi_window() {
    let (iommu, ..) = setup();
    let reply = iommu.0.request(&probe(EP), PROBE_SIZE + TAIL_LEN).unwrap();
    let (props, tail) = reply.split_at(PROBE_SIZE);
    assert_eq!(tail, [S_OK, 0, 0, 0]);
    let u64_at = |at: usize| u64::from_le_bytes(props[at..at + 8].try_into().unwrap());
    assert_eq!(props[..8], [1, 0, 20, 0, RESV_MEM_T_MSI, 0, 0, 0]);
    assert_eq!((u64_at(8), u64_at(16)), (0xfee0_0000, 0xfeef_ffff));
    assert!(
        props[RESV_MEM_LEN..].iter().all(|&b| b == 0),
        "then the end"
    );

    let unknown = iommu
        .0
        .request(&probe(0x300), PROBE_SIZE + TAIL_LEN)
        .unwrap();
    assert_eq!(unknown[PROBE_SIZE], S_NOENT);
    let short = iommu.0.request(&probe(EP), 8 + TAIL_LEN).unwrap();
    assert_eq!(
        short,
        [0; 8]
            .into_iter()
            .chain([S_INVAL, 0, 0, 0])
            .collect::<Vec<_>>()
    );
}

/// 5.13.6.2
#[test]
fn malformed_requests() {
    let (iommu, ..) = setup();
    assert_eq!(
        iommu.0.request(&[9, 0, 0, 0], TAIL_LEN),
        None,
        "unknown type"
    );
    assert_eq!(iommu.0.request(&[], TAIL_LEN), None);
    assert_eq!(
        iommu.0.request(&attach(1, EP, 0), 2),
        None,
        "no room for the tail"
    );
    assert_eq!(status(&iommu, &attach(1, EP, 0)[..12]), S_INVAL, "short");
}

/// With bypass off, an endpoint attached to no domain reaches nothing.
#[test]
fn bypass_can_be_turned_off() {
    let (mut iommu, _, ep) = setup();
    let bypass = |iommu: &Iommu| {
        let mut b = [0];
        iommu.read_config(config::BYPASS as u64, &mut b);
        b[0]
    };
    iommu.write_config(config::BYPASS as u64, &[0xfe]);
    assert_eq!(bypass(&iommu), 0);
    assert!(!reaches(&ep, 0));
    iommu.write_config(config::BYPASS as u64, &[1]);
    assert!(reaches(&ep, 0));
}

/// 5.13.5: a reset detaches every endpoint.
#[test]
fn reset_detaches() {
    let (mut iommu, _, ep) = setup();
    assert_eq!(status(&iommu, &attach(1, EP, 0)), S_OK);
    assert!(!reaches(&ep, 0));
    iommu.reset();
    assert!(reaches(&ep, 0));
    assert_eq!(status(&iommu, &map(1, (0, 0xfff), 0, RW)), S_NOENT);
}

/// A function the hierarchy loses, by surprise removal or a new bus
/// number, leaves its endpoint attached until the driver detaches it.
#[test]
fn endpoints_follow_the_hierarchy() {
    let (iommu, _, ep) = setup();
    assert_eq!(status(&iommu, &attach(1, EP, 0)), S_OK);
    iommu
        .0
        .sync(vec![(Bdf::new(3, 0, 0), Arc::clone(ep.iommu()))]);
    assert!(reaches(&ep, 0), "unattached at its new address");
    assert_eq!(status(&iommu, &map(1, (0, 0xfff), 0, RW)), S_OK);
    assert_eq!(status(&iommu, &attach(1, EP2, 0)), S_NOENT, "gone");
    assert_eq!(status(&iommu, &detach(1, EP)), S_OK, "attached, if gone");
    assert_eq!(status(&iommu, &detach(1, EP)), S_NOENT);
    assert_eq!(status(&iommu, &map(1, (0, 0xfff), 0, RW)), S_NOENT);
    assert_eq!(status(&iommu, &attach(1, 0x300, 0)), S_OK);
}

/// A function that comes to an attached endpoint reaches its domain.
#[test]
fn a_function_takes_its_endpoints_domain() {
    let (iommu, ram, ep) = setup();
    assert_eq!(status(&iommu, &attach(1, EP, 0)), S_OK);
    assert_eq!(status(&iommu, &map(1, (IOVA, IOVA + 0xfff), 0, RW)), S_OK);
    iommu.0.sync(Vec::new());
    assert!(reaches(&ep, 0), "unattached, gone");
    let new = dma::memory(&ram);
    iommu
        .0
        .sync(vec![(Bdf::from_id(EP as u16), Arc::clone(new.iommu()))]);
    assert!(reaches(&new, IOVA));
    assert!(!reaches(&new, 0));
}

/// A chain may have room for far more than the device answers.
#[test]
fn a_probe_with_too_much_room() {
    let (iommu, ..) = setup();
    assert_eq!(iommu.0.request(&probe(EP), 1 << 40), None);
}

#[test]
fn a_mapping_of_every_address() {
    let (iommu, ..) = setup();
    assert_eq!(status(&iommu, &attach(1, EP, 0)), S_OK);
    assert_eq!(status(&iommu, &map(1, (0, u64::MAX), 0, RW)), S_RANGE);
}

#[test]
fn a_domain_runs_out_of_mappings() {
    let (iommu, ..) = setup();
    assert_eq!(status(&iommu, &attach(1, EP, 0)), S_OK);
    let page = |n: u64| (n * PAGE, n * PAGE + PAGE - 1);
    for n in 0..MAPPINGS as u64 {
        assert_eq!(status(&iommu, &map(1, page(n), 0, RW)), S_OK);
    }
    let one_more = map(1, page(MAPPINGS as u64), 0, RW);
    assert_eq!(status(&iommu, &one_more), S_NOMEM);
    assert_eq!(status(&iommu, &unmap(1, page(0))), S_OK);
    assert_eq!(status(&iommu, &one_more), S_OK);
}

/// Fails to map or unmap while it is told to.
#[derive(Clone, Debug, Default)]
struct Failing(Arc<AtomicBool>);

impl Failing {
    fn result(&self) -> io::Result<()> {
        if self.0.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::OutOfMemory.into());
        }
        Ok(())
    }
}

impl Mapper for Failing {
    fn map(&mut self, _: &Mapping, _: FileOffset) -> io::Result<()> {
        self.result()
    }

    fn unmap(&mut self, _: u64, _: u64) -> io::Result<()> {
        self.result()
    }
}

/// The driver must not take a page back that a device still reaches, nor
/// give a device an address that leads nowhere.
#[test]
fn the_driver_is_told_when_the_host_fails() {
    let (iommu, ram, ep) = setup();
    let fails = Failing::default();
    let passed = Requester::new(&ram, Some(Box::new(fails.clone()))).unwrap();
    iommu.0.sync(vec![
        (Bdf::from_id(EP as u16), Arc::clone(ep.iommu())),
        (Bdf::from_id(EP2 as u16), Arc::new(passed)),
    ]);
    for ep in [EP, EP2] {
        assert_eq!(status(&iommu, &attach(1, ep, 0)), S_OK);
    }
    let page = (IOVA, IOVA + 0xfff);
    let fail = |on| fails.0.store(on, Ordering::Relaxed);

    fail(true);
    assert_eq!(status(&iommu, &map(1, page, 0, RW)), S_DEVERR);
    assert!(!reaches(&ep, IOVA), "nor does the other endpoint");
    fail(false);
    assert_eq!(status(&iommu, &map(1, page, 0, RW)), S_OK);

    fail(true);
    assert_eq!(status(&iommu, &unmap(1, page)), S_DEVERR);
    assert_eq!(status(&iommu, &map(1, page, 0, RW)), S_INVAL, "still there");
    fail(false);
    assert_eq!(status(&iommu, &unmap(1, page)), S_OK);
    assert_eq!(status(&iommu, &map(1, page, 0, RW)), S_OK);
}
