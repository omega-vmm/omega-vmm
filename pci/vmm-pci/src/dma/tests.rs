use super::*;
use crate::dma::ram;
use std::sync::Arc;
use vm_memory::{Bytes, GuestMemory};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Map {
        iova: u64,
        len: u64,
        offset: u64,
        perm: Permissions,
    },
    Unmap {
        iova: u64,
        len: u64,
    },
}

#[derive(Debug, Default, Clone)]
struct Recorder(Arc<Mutex<Vec<Op>>>);

impl Recorder {
    fn take(&self) -> Vec<Op> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

impl Mapper for Recorder {
    fn map(&mut self, m: &Mapping, _file: &File, offset: u64) -> io::Result<()> {
        let (iova, len, perm) = (m.iova, m.len, m.perm);
        self.0.lock().unwrap().push(Op::Map {
            iova,
            len,
            offset,
            perm,
        });
        Ok(())
    }

    fn unmap(&mut self, iova: u64, len: u64) -> io::Result<()> {
        self.0.lock().unwrap().push(Op::Unmap { iova, len });
        Ok(())
    }
}

const LOW: u64 = 0x10000;
const HIGH: u64 = 0x10_0000;

/// RAM at 0 and `HIGH`, `LOW` bytes each, as one function's DMA sees it.
fn setup() -> (Memory, Recorder) {
    let ram = ram(&[0..LOW, HIGH..HIGH + LOW]).unwrap();
    let rec = Recorder::default();
    let r = Requester::new(ram.clone(), Some(Box::new(rec.clone())));
    (Memory::new(&ram, r), rec)
}

fn map(iova: u64, len: u64, gpa: u64, perm: Permissions) -> Mapping {
    Mapping {
        iova,
        len,
        gpa,
        perm,
    }
}

#[test]
fn a_function_reaches_all_ram_at_first() {
    let (mem, rec) = setup();
    let rw = Permissions::ReadWrite;
    let identity = |iova, offset| Op::Map {
        iova,
        len: LOW,
        offset,
        perm: rw,
    };
    assert_eq!(rec.take(), [identity(0, 0), identity(HIGH, LOW)]);
    mem.write_obj(7_u32, GuestAddress(HIGH + 8)).unwrap();
    let phys = mem.physical_memory().is_none();
    assert!(phys, "through the IOMMU");
    assert_eq!(
        mem.translated
            .get_backend()
            .read_obj::<u32>(GuestAddress(HIGH + 8))
            .unwrap(),
        7
    );
}

#[test]
fn mappings_replace_the_identity() {
    let (mem, rec) = setup();
    rec.take();
    let r = mem.iommu();
    mem.translated
        .get_backend()
        .write_obj(9_u32, GuestAddress(HIGH + 0x2000))
        .unwrap();
    r.set([map(0x4000_0000, 0x1000, HIGH + 0x2000, Permissions::Read)]);
    assert_eq!(
        rec.take(),
        [
            Op::Unmap { iova: 0, len: LOW },
            Op::Unmap {
                iova: HIGH,
                len: LOW
            },
            Op::Map {
                iova: 0x4000_0000,
                len: 0x1000,
                offset: LOW + 0x2000,
                perm: Permissions::Read
            },
        ]
    );
    let at = GuestAddress(0x4000_0000);
    assert_eq!(mem.read_obj::<u32>(at).unwrap(), 9);
    assert!(mem.write_obj(1_u32, at).is_err(), "read only");
    assert!(mem.read_obj::<u32>(GuestAddress(HIGH)).is_err(), "unmapped");
    assert!(
        mem.read_obj::<u64>(GuestAddress(0x4000_0ffc)).is_err(),
        "runs past the mapping"
    );
    assert_eq!(r.refused(), 3);

    r.unmap(0x4000_0000);
    assert_eq!(
        rec.take(),
        [Op::Unmap {
            iova: 0x4000_0000,
            len: 0x1000
        }]
    );
    assert!(mem.read_obj::<u32>(at).is_err());
    r.bypass();
    assert_eq!(rec.take().len(), 2);
    r.bypass();
    assert_eq!(rec.take(), [], "nothing changed");
}

#[test]
fn only_ram_reaches_the_device() {
    let (mem, rec) = setup();
    rec.take();
    let r = mem.iommu();
    r.set([
        map(0, 0x1000, 0xfe00_0000, Permissions::ReadWrite),
        map(0x1000, 0x1000, LOW - 0x800, Permissions::ReadWrite),
        map(0x2000, 0x1000, 0, Permissions::No),
    ]);
    assert_eq!(
        rec.take(),
        [
            Op::Unmap { iova: 0, len: LOW },
            Op::Unmap {
                iova: HIGH,
                len: LOW
            },
        ],
        "and maps none: not RAM, not all RAM, no access"
    );
    assert!(mem.read_obj::<u8>(GuestAddress(0)).is_err());
    assert!(mem.read_obj::<u8>(GuestAddress(0x2000)).is_err());
}

#[test]
fn an_update_changes_only_what_differs_in_its_range() {
    let (mem, rec) = setup();
    let r = mem.iommu();
    let rw = Permissions::ReadWrite;
    r.set([
        map(0, 0x1000, 0, rw),
        map(0x1000, 0x2000, 0x1000, rw),
        map(0x4000, 0x1000, 0x4000, rw),
    ]);
    rec.take();
    r.update(
        &(0x2000..0x5000),
        [
            map(0x2000, 0x1000, 0x2000, rw),
            map(0x4000, 0x1000, 0x4000, rw),
        ],
    );
    assert_eq!(
        rec.take(),
        [
            Op::Unmap {
                iova: 0x1000,
                len: 0x2000
            },
            Op::Map {
                iova: 0x2000,
                len: 0x1000,
                offset: 0x2000,
                perm: rw
            },
        ],
        "the mapping that overlaps the range's start is replaced, the same one kept"
    );
    assert!(
        mem.read_obj::<u8>(GuestAddress(0)).is_ok(),
        "outside the range"
    );
    assert!(mem.read_obj::<u8>(GuestAddress(0x1000)).is_err());
}

#[test]
fn every_change_of_the_mappings_ends_a_bypass() {
    let (mem, _) = setup();
    let r = mem.iommu();
    let reaches = |addr| mem.read_obj::<u32>(GuestAddress(addr)).is_ok();
    let page = map(0x4000_0000, 0x1000, HIGH, Permissions::Read);

    assert!(reaches(0));
    r.set([]);
    assert!(!reaches(0));
    r.bypass();
    assert!(reaches(0));
    r.unmap(0);
    assert!(!reaches(0) && reaches(HIGH));
    r.bypass();
    r.map(page);
    assert!(reaches(page.iova));
    r.bypass();
    assert!(reaches(0) && !reaches(page.iova));
    r.update(&(0..LOW), []);
    assert!(!reaches(0) && reaches(HIGH));
}

/// A change waits for the I/O begun before it, and for no other.
#[test]
fn taking_a_mapping_away_waits_for_io_in_flight() {
    let (mem, _) = setup();
    let page = |n: u64| map(n * 0x1000, 0x1000, 0, Permissions::ReadWrite);
    mem.iommu().set([page(0), page(1), page(2)]);
    let changes: [fn(&Requester); 3] = [|r| r.unmap(0), |r| r.set([]), Requester::bypass];
    for change in changes {
        let before = mem.begin();
        mem.iommu().map(page(3));
        let requester = Arc::clone(mem.iommu());
        let change = std::thread::spawn(move || change(&requester));
        let during = loop {
            let io = mem.begin();
            if io.epoch() != before.epoch() {
                break io;
            }
            assert!(!change.is_finished());
        };
        assert!(!change.is_finished());
        drop(before);
        change.join().unwrap();
        drop(during);
        mem.iommu().set([page(1)]);
    }
}

/// An access whose end wraps reaches nothing, mapped or not.
#[test]
fn an_access_past_the_last_address_fails() {
    let (mem, _) = setup();
    mem.iommu().set([map(0, 0x1000, 0, Permissions::ReadWrite)]);
    let end = GuestAddress(u64::MAX - 3);
    assert!(mem.read_obj::<u64>(end).is_err());
    assert!(!mem.check_range(end, 8, Permissions::Read));
    assert_eq!(mem.iommu().translation(end.0), None);
}

/// So does a change for an access that has looked its memory up, whether
/// the IOMMU translated it or the function bypassed the IOMMU.
#[test]
fn taking_a_mapping_away_waits_for_an_access() {
    for bypass in [true, false] {
        let (mem, _) = setup();
        if !bypass {
            mem.iommu().set([map(0, 0x1000, 0, Permissions::ReadWrite)]);
        }
        let access = mem.get_slices(GuestAddress(0), 8, Permissions::Write);
        let requester = Arc::clone(mem.iommu());
        let change = std::thread::spawn(move || requester.set([]));
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(!change.is_finished(), "bypass: {bypass}");
        drop(access);
        change.join().unwrap();
        assert!(mem.read_obj::<u8>(GuestAddress(0)).is_err());
    }
}

#[test]
fn taking_a_mapping_away_waits_for_every_thread() {
    let (mem, _) = setup();
    let io = mem.for_thread().begin();
    let requester = Arc::clone(mem.iommu());
    let change = std::thread::spawn(move || requester.set([]));
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert!(!change.is_finished());
    drop(io);
    change.join().unwrap();
}

/// Tables that map the pages listed, each to the first of RAM.
#[derive(Debug, Clone, Default)]
struct Pages(Arc<Mutex<Vec<u64>>>);

impl Walker for Pages {
    fn walk(&self, range: &Range<u64>) -> Translations {
        let pages = self.0.lock().unwrap();
        let pages = pages.iter().map(|n| n * 0x1000);
        let pages = pages.filter(|&at| at < range.end && range.start < at + 0x1000);
        Translations::Mappings(
            pages
                .map(|at| map(at, 0x1000, 0, Permissions::ReadWrite))
                .collect(),
        )
    }

    fn ats(&self) -> bool {
        true
    }
}

/// I/O that a change of the tables waits for can still look up more.
#[test]
fn io_in_flight_may_walk_while_a_change_waits() {
    let mem = memory(&ram(std::slice::from_ref(&(0..0x10000))).unwrap());
    let tables = Pages(Arc::new(Mutex::new(vec![1, 2])));
    mem.iommu().follow(Box::new(tables.clone()));
    let reads = |n: u64| mem.read_obj::<u8>(GuestAddress(n * 0x1000)).is_ok();
    assert!(!reads(0));
    assert!(reads(1));

    let changes: [fn(&Requester, Pages); 2] = [
        |r, _| r.invalidate(&(0x1000..0x2000)),
        |r, tables| r.follow(Box::new(tables)),
    ];
    for change in changes {
        let io = mem.begin();
        let (requester, tables) = (Arc::clone(mem.iommu()), tables.clone());
        let change = std::thread::spawn(move || change(&requester, tables));
        while mem.begin().epoch() == io.epoch() {
            assert!(!change.is_finished());
        }
        assert!(reads(2));
        assert!(!change.is_finished());
        drop(io);
        change.join().unwrap();
    }

    tables.0.lock().unwrap().clear();
    assert!(reads(2), "cached");
    mem.iommu().invalidate(&(0..u64::MAX));
    assert!(!reads(2));
}
