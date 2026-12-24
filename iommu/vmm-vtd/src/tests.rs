mod model;

use super::*;
use std::sync::Mutex;
use vm_memory::Permissions;
use vmm_pci::dma::{self, ram};
use vmm_pci::{Msis, recording_irq};

const RAM: u64 = 0x60_0000;
const ROOT: u64 = 0x1000;
const CONTEXTS: u64 = 0x2000;
const PML4: u64 = 0x3000;
const PDPT: u64 = 0x4000;
const PD: u64 = 0x5000;
const PT: u64 = 0x6000;
const QUEUE: u64 = 0x7000;
const STATUS: u64 = 0x8000;
const DATA: u64 = 0x10_0000;
const IOVA: u64 = 0x4000_0000;
/// 01:00.0
const SID: u16 = 0x0100;
const DOMAIN: u64 = 5;
const RW: u64 = 3;

struct Vm {
    unit: RemappingUnit,
    ram: GuestMemoryMmap,
    /// The function's view of memory.
    dma: dma::Memory,
    msis: Msis,
    tail: u64,
}

impl Vm {
    /// One function, 01:00.0, whose IOVA maps DATA through 4-level tables
    /// it has not yet been told of.
    fn new() -> Self {
        Self::with(true)
    }

    fn with(caching: bool) -> Self {
        let ram = ram(std::slice::from_ref(&(0..RAM))).unwrap();
        let (irq, msis) = recording_irq();
        let unit = RemappingUnit::new(ram.clone(), irq, caching);
        let dma = dma::memory(&ram);
        unit.sync(vec![(Bdf::from_id(SID), Arc::clone(dma.iommu()))]);
        let vm = Self {
            unit,
            ram,
            dma,
            msis,
            tail: 0,
        };
        vm.put(ROOT + 16, CONTEXTS | 1);
        vm.set_context(PML4 | 1, 2 | DOMAIN << 8);
        vm.put(PML4, PDPT | RW);
        vm.put(PDPT + 8, PD | RW);
        vm.put(PD, PT | RW);
        vm.put(PT, DATA | RW);
        vm.ram
            .write_obj(0x1234_5678_u32, GuestAddress(DATA))
            .unwrap();
        vm
    }

    fn put(&self, at: u64, entry: u64) {
        self.ram.write_obj(entry, GuestAddress(at)).unwrap();
    }

    fn set_context(&self, lo: u64, hi: u64) {
        self.put(CONTEXTS, lo);
        self.put(CONTEXTS + 8, hi);
    }

    fn write(&self, at: u64, value: u64) {
        self.unit.write(at, &value.to_le_bytes());
    }

    fn write32(&self, at: u64, value: u32) {
        self.unit.write(at, &value.to_le_bytes());
    }

    fn read32(&self, at: u64) -> u32 {
        let mut data = [0; 4];
        self.unit.read(at, &mut data);
        u32::from_le_bytes(data)
    }

    fn read(&self, at: u64) -> u64 {
        let mut data = [0; 8];
        self.unit.read(at, &mut data);
        u64::from_le_bytes(data)
    }

    /// Sets the root table and turns on queued invalidation and
    /// translation, as Linux does.
    fn enable(&self) {
        self.write(RTADDR, ROOT);
        self.write32(GCMD, SRTP);
        self.write(IQA, QUEUE);
        self.write(IQT, 0);
        self.write32(GCMD, QIE);
        self.write32(GCMD, QIE | TE);
    }

    fn submit(&mut self, descriptor: [u64; 2]) {
        self.ram
            .write_obj(descriptor, GuestAddress(QUEUE + self.tail))
            .unwrap();
        self.tail += 16;
        self.write(IQT, self.tail);
    }

    fn invalidate_page(&mut self, iova: u64) {
        self.submit([2 | 3 << 4 | DOMAIN << 16, iova]);
    }

    fn reads(&self, iova: u64) -> Option<u32> {
        self.dma.read_obj(GuestAddress(iova)).ok()
    }

    fn writes(&self, iova: u64) -> bool {
        self.dma.write_obj(0_u32, GuestAddress(iova)).is_ok()
    }
}

#[test]
fn registers() {
    let vm = Vm::new();
    assert_eq!(vm.read32(VER), 0x10);
    let cap = vm.read(CAP);
    assert_ne!(cap & 1 << 7, 0, "Caching Mode");
    assert_eq!((cap >> 16) & 0x3f, 47, "MGAW");
    assert_eq!(((cap >> 24) & 0x3ff) * 16, FRCD);
    let ecap = vm.read(ECAP);
    assert_eq!(
        ecap & 0b111,
        0b111,
        "coherent, queued invalidation, Device-TLBs"
    );
    assert_eq!(((ecap >> 8) & 0x3ff) * 16, IVA);
    assert_eq!(vm.read32(GCMD + 4), 0);
    vm.write(RTADDR, ROOT);
    vm.write32(GCMD, SRTP);
    assert_eq!(vm.read32(GCMD + 4), SRTP, "RTPS");
    assert_eq!(vm.read32(GCMD), 0, "GCMD reads as 0");
    assert_eq!(vm.read32(IECTL), IM, "masked from reset");
}

#[test]
fn translation_starts_off() {
    let vm = Vm::new();
    assert_eq!(vm.reads(DATA), Some(0x1234_5678));
    assert_eq!(vm.reads(IOVA), None);
}

#[test]
fn a_function_reaches_what_its_tables_map() {
    let vm = Vm::new();
    vm.enable();
    assert_eq!(vm.reads(IOVA), Some(0x1234_5678));
    assert_eq!(vm.reads(DATA), None);
    assert_eq!(vm.reads(IOVA + 0x1000), None);
    vm.write32(GCMD, QIE);
    assert_eq!(vm.reads(DATA), Some(0x1234_5678), "translation off");
}

#[test]
fn changes_take_effect_when_invalidated() {
    let mut vm = Vm::new();
    vm.enable();
    vm.put(PT + 8, DATA | RW);
    assert_eq!(vm.reads(IOVA + 0x1000), None, "caching mode");
    vm.invalidate_page(IOVA + 0x1000);
    assert_eq!(vm.reads(IOVA + 0x1000), Some(0x1234_5678));

    vm.put(PT, 0);
    assert!(vm.reads(IOVA).is_some());
    vm.invalidate_page(IOVA);
    assert_eq!(vm.reads(IOVA), None);
    assert!(
        vm.reads(IOVA + 0x1000).is_some(),
        "only the page invalidated"
    );

    vm.put(PT + 8, 0);
    vm.submit([2 | 2 << 4 | 7 << 16, 0]);
    assert!(vm.reads(IOVA + 0x1000).is_some(), "another domain");
    vm.submit([2 | 2 << 4 | DOMAIN << 16, 0]);
    assert_eq!(vm.reads(IOVA + 0x1000), None);
}

#[test]
fn a_page_selective_invalidation_covers_its_mask() {
    let mut vm = Vm::new();
    vm.enable();
    vm.put(PT + 3 * 8, DATA | RW);
    vm.invalidate_page(IOVA + 2 * 0x1000);
    assert_eq!(vm.reads(IOVA + 3 * 0x1000), None);
    vm.invalidate_page(IOVA | 2);
    assert!(vm.reads(IOVA + 3 * 0x1000).is_some());
}

#[test]
fn permissions_are_those_of_every_level() {
    let mut vm = Vm::new();
    vm.enable();
    assert!(vm.writes(IOVA));
    vm.put(PT, DATA | 1);
    vm.invalidate_page(IOVA);
    assert!(vm.reads(IOVA).is_some());
    assert!(!vm.writes(IOVA));
    vm.put(PT, DATA | RW);
    vm.put(PD, PT | 1);
    vm.invalidate_page(IOVA);
    assert!(!vm.writes(IOVA));
}

#[test]
fn large_pages() {
    let mut vm = Vm::new();
    vm.enable();
    vm.put(PD + 8, 0x20_0000 | 1 << 7 | RW);
    vm.put(PDPT + 16, 1 << 7 | RW);
    vm.submit([2 | 2 << 4 | DOMAIN << 16, 0]);
    vm.ram.write_obj(7_u32, GuestAddress(0x3f_fffc)).unwrap();
    assert_eq!(vm.reads(IOVA + 0x40_0000 - 4), Some(7), "2 MiB");
    assert_eq!(vm.reads(0x8000_0000 + 0x3f_fffc), Some(7), "1 GiB");
}

#[test]
fn contexts_take_effect_when_invalidated() {
    let mut vm = Vm::new();
    vm.enable();
    vm.set_context(2 << 2 | 1, DOMAIN << 8);
    assert_eq!(vm.reads(DATA), None);
    vm.submit([1 | 3 << 4 | u64::from(SID) << 32, 0]);
    assert_eq!(vm.reads(DATA), Some(0x1234_5678), "pass-through");

    vm.set_context(0, 0);
    vm.submit([1 | 2 << 4 | 9 << 16, 0]);
    assert!(vm.reads(DATA).is_some(), "another domain");
    vm.submit([1 | 2 << 4 | DOMAIN << 16, 0]);
    assert_eq!(vm.reads(DATA), None, "blocked");

    vm.set_context(PML4 | 1, 1 | DOMAIN << 8);
    vm.put(PML4 + 8, PD | RW);
    vm.write(CCMD, ICC | 1 << 61);
    assert_eq!(vm.read(CCMD) >> 59 & 3, 1, "done globally");
    assert_eq!(vm.reads(0x4000_0000), Some(0x1234_5678), "3 levels");
}

#[test]
fn a_function_mask_reaches_its_device() {
    let mut vm = Vm::new();
    vm.enable();
    vm.set_context(2 << 2 | 1, DOMAIN << 8);
    vm.submit([1 | 3 << 4 | 0x0107 << 32, 0]);
    assert_eq!(vm.reads(DATA), None);
    vm.submit([1 | 3 << 4 | 0x0107 << 32 | 3 << 48, 0]);
    assert!(vm.reads(DATA).is_some());
}

#[test]
fn register_based_iotlb_invalidation() {
    let vm = Vm::new();
    vm.enable();
    vm.put(PT + 8, DATA | RW);
    vm.write(IVA, IOVA + 0x1000);
    vm.write(IOTLB, IVT | 3 << 60 | DOMAIN << 32);
    assert_eq!(vm.read(IOTLB) & (IVT | 3 << 57), 3 << 57);
    assert!(vm.reads(IOVA + 0x1000).is_some());
}

#[test]
fn a_wait_writes_its_status_and_interrupts() {
    let mut vm = Vm::new();
    vm.enable();
    vm.submit([5 | 1 << 5 | 0xd0e << 32, STATUS]);
    assert_eq!(vm.ram.read_obj::<u32>(GuestAddress(STATUS)).unwrap(), 0xd0e);

    vm.write(IEADDR, 0xfee0_0000);
    vm.write32(IECTL + 4, 0x41);
    vm.submit([5 | 1 << 4, 0]);
    assert_eq!(vm.read32(ICS + 4), IWC);
    assert!(vm.msis.lock().unwrap().is_empty(), "masked");
    assert_eq!(vm.read32(IECTL), IM | IP);
    vm.write32(IECTL, 0);
    assert_eq!(*vm.msis.lock().unwrap(), [(0xfee0_0000, 0x41)]);
    vm.write32(ICS + 4, IWC);
    assert_eq!(vm.read32(ICS + 4), 0);
}

#[test]
fn a_bad_descriptor_stops_the_queue() {
    let mut vm = Vm::new();
    vm.enable();
    vm.submit([0xf, 0]);
    assert_eq!(vm.read32(FSTS + 4), IQE);
    assert_eq!(vm.read(IQH), 0);
    vm.ram
        .write_obj([5_u64 | 1 << 5 | 1 << 32, STATUS], GuestAddress(QUEUE))
        .unwrap();
    vm.write32(FSTS + 4, IQE);
    assert_eq!(vm.read(IQH), 16);
    assert_eq!(vm.ram.read_obj::<u32>(GuestAddress(STATUS)).unwrap(), 1);
}

#[test]
fn a_function_takes_its_requester_ids_context() {
    let vm = Vm::new();
    vm.enable();
    let other = dma::memory(&vm.ram);
    vm.unit
        .sync(vec![(Bdf::from_id(SID), Arc::clone(other.iommu()))]);
    assert!(other.read_obj::<u32>(GuestAddress(IOVA)).is_ok());
}

/// The invalidations that reach a function's Device-TLB.
#[derive(Clone, Debug, Default)]
struct Invalidations(Arc<Mutex<Vec<(Bdf, u64, u64)>>>);

impl dma::DeviceTlb for Invalidations {
    fn invalidate(&self, function: Bdf, addr: u64, size: u64) -> std::io::Result<()> {
        self.0.lock().unwrap().push((function, addr, size));
        Ok(())
    }
}

#[test]
fn a_device_tlb_context_lets_the_function_use_ats() {
    let mut vm = Vm::new();
    let invalidations = Invalidations::default();
    let requester =
        Requester::new(vm.ram.clone(), None).with_device_tlb(Box::new(invalidations.clone()));
    let requester = Arc::new(requester);
    vm.unit
        .sync(vec![(Bdf::from_id(SID), Arc::clone(&requester))]);
    vm.enable();
    assert!(!requester.ats(), "untranslated requests only");
    assert_eq!(
        requester.translation(IOVA),
        Some((DATA, Permissions::ReadWrite))
    );

    vm.set_context(PML4 | 1 << 2 | 1, 2 | DOMAIN << 8);
    vm.submit([1 | 1 << 4, 0]);
    assert!(requester.ats(), "Device-TLB");
    assert_eq!(
        requester.translation(IOVA),
        Some((DATA, Permissions::ReadWrite))
    );

    let sid = u64::from(SID) << 32;
    vm.submit([3 | sid, IOVA]);
    vm.submit([3 | sid, IOVA | 0x1000 | 1]);
    vm.submit([3 | sid, 0x7fff_ffff_ffff_f001]);
    vm.submit([3 | 0x0200 << 32, IOVA]);
    let function = Bdf::from_id(SID);
    let want = [
        (function, IOVA, 0x1000),
        (function, IOVA, 0x4000),
        (function, 0, 1 << 48),
    ];
    assert_eq!(*invalidations.0.lock().unwrap(), want, "none to 02:00.0");
    assert_eq!(vm.read32(FSTS + 4), 0);

    vm.set_context(PML4 | 1, 2 | DOMAIN << 8);
    vm.submit([1 | 1 << 4, 0]);
    assert!(!requester.ats());
}

#[test]
fn reset_turns_translation_off() {
    let vm = Vm::new();
    vm.enable();
    assert_eq!(vm.reads(IOVA), Some(0x1234_5678));
    assert_eq!(vm.reads(DATA), None);
    vm.unit.reset();
    assert_eq!((vm.read(RTADDR), vm.read(IQA), vm.read(GCMD)), (0, 0, 0));
    assert_eq!(vm.reads(DATA), Some(0x1234_5678), "untranslated");
}

/// A table that is its own child maps 2^36 pages.
#[test]
fn tables_that_loop_end() {
    let vm = Vm::new();
    for i in 0..512 {
        vm.put(PML4 + i * 8, PML4 | RW);
    }
    vm.enable();
    assert_eq!(
        vm.dma.read_obj::<u64>(GuestAddress(0)).ok(),
        Some(PML4 | RW)
    );
}

/// Tables that loop and map nothing are walked no longer.
#[test]
fn empty_tables_that_loop_end() {
    let vm = Vm::new();
    for i in 0..512 {
        vm.put(PML4 + i * 8, PDPT | RW);
        vm.put(PDPT + i * 8, PD | RW);
        vm.put(PD + i * 8, PT | RW);
    }
    vm.put(PT, 0);
    vm.enable();
    assert!(vm.dma.read_obj::<u64>(GuestAddress(0)).is_err());
}

/// The IOTLB register takes any address and mask.
#[test]
fn a_register_invalidation_past_the_last_address() {
    let vm = Vm::new();
    vm.enable();
    for address in [!0, !0xfff, 0x3f] {
        vm.write(IVA, address);
        vm.write(IOTLB, IVT | 3 << 60 | DOMAIN << 32);
        assert_eq!(vm.read(IOTLB) & IVT, 0);
    }
}

#[test]
fn a_queue_past_the_last_address_stops() {
    let vm = Vm::new();
    vm.enable();
    vm.write(IQA, !0xfff | 7);
    vm.write(IQT, 0x7_0000);
    assert_eq!(vm.read32(FSTS + 4), IQE);
}

#[test]
fn a_tail_outside_the_queue_stops_it() {
    let vm = Vm::new();
    // Interrupt entry cache invalidations, which do nothing.
    for at in (QUEUE..QUEUE + 0x1000).step_by(16) {
        vm.put(at, 4);
    }
    vm.enable();
    vm.write(IQT, 0x1000);
    assert_eq!(vm.read32(FSTS + 4), IQE);
}

#[test]
fn without_caching_mode_new_entries_need_no_invalidation() {
    let mut vm = Vm::with(false);
    assert_eq!(vm.read(CAP) & CM, 0);
    vm.set_context(0, 0);
    vm.enable();
    assert_eq!(vm.reads(IOVA), None, "no context");
    vm.set_context(PML4 | 1, 2 | DOMAIN << 8);
    assert_eq!(vm.reads(IOVA), Some(0x1234_5678));
    assert_eq!(vm.reads(DATA), None);
    vm.put(PT + 8, DATA | 1);
    assert!(!vm.writes(IOVA + 0x1000));
    assert_eq!(vm.reads(IOVA + 0x1000), Some(0x1234_5678));

    vm.put(PT, 0);
    vm.put(PT + 8, 0);
    vm.invalidate_page(IOVA);
    assert_eq!(vm.reads(IOVA), None);
    vm.submit([2 | 2 << 4 | DOMAIN << 16, 0]);
    assert_eq!(vm.reads(IOVA + 0x1000), None);
}

/// Whatever of the table the large page replaced is still cached.
#[test]
fn a_large_page_goes_with_any_page_of_it() {
    let mut vm = Vm::with(false);
    vm.put(PT + 8, DATA | RW);
    vm.enable();
    assert!(vm.reads(IOVA + 0x1000).is_some());
    vm.put(PD, 0x20_0000 | 1 << 7 | RW);
    assert!(vm.reads(IOVA + 0x3000).is_some());

    vm.put(PD, 0);
    vm.invalidate_page(IOVA + 0x2000);
    assert_eq!(vm.reads(IOVA + 0x3000), None);
}

#[test]
fn without_caching_mode_contexts_take_effect_when_invalidated() {
    let mut vm = Vm::with(false);
    vm.set_context(2 << 2 | 1, DOMAIN << 8);
    vm.enable();
    assert_eq!(vm.reads(DATA), Some(0x1234_5678), "pass-through");
    vm.set_context(PML4 | 1 << 2 | 1, 2 | DOMAIN << 8);
    vm.submit([1 | 2 << 4 | DOMAIN << 16, 0]);
    assert_eq!(vm.reads(DATA), None);
    assert_eq!(vm.reads(IOVA), Some(0x1234_5678));
    assert!(vm.dma.iommu().ats());
    assert_eq!(
        vm.dma.iommu().translation(IOVA),
        Some((DATA, Permissions::ReadWrite))
    );
    vm.unit.reset();
    assert_eq!(vm.reads(DATA), Some(0x1234_5678), "translation off");
    assert!(!vm.dma.iommu().ats());
}
