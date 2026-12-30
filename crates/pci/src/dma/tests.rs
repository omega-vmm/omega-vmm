use super::*;
use std::os::fd::{AsRawFd, RawFd};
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
    /// At `offset` in the dma-buf with this descriptor.
    MapBar {
        iova: u64,
        len: u64,
        fd: RawFd,
        offset: u64,
        perm: Permissions,
    },
}

/// Picks what a `Recorder` fails to do.
type Fails = fn(&Op) -> bool;

/// Records what it does, and fails to do what `fails` picks.
#[derive(Debug, Clone)]
struct Recorder {
    ops: Arc<Mutex<Vec<Op>>>,
    fails: Arc<Mutex<Fails>>,
}

impl Default for Recorder {
    fn default() -> Self {
        Self {
            ops: Arc::default(),
            fails: Arc::new(Mutex::new(|_| false)),
        }
    }
}

impl Recorder {
    fn take(&self) -> Vec<Op> {
        std::mem::take(&mut *self.ops.lock().unwrap())
    }

    fn fail(&self, which: Fails) {
        *self.fails.lock().unwrap() = which;
    }

    fn record(&self, op: Op) -> io::Result<()> {
        if self.fails.lock().unwrap()(&op) {
            return Err(io::ErrorKind::OutOfMemory.into());
        }
        self.ops.lock().unwrap().push(op);
        Ok(())
    }
}

impl Mapper for Recorder {
    fn map(&mut self, m: &Mapping, at: FileOffset) -> io::Result<()> {
        let (iova, len, perm) = (m.iova, m.len, m.perm);
        let offset = at.start();
        self.record(Op::Map {
            iova,
            len,
            offset,
            perm,
        })
    }

    fn unmap(&mut self, iova: u64, len: u64) -> io::Result<()> {
        self.record(Op::Unmap { iova, len })
    }

    fn maps_bars(&self) -> bool {
        true
    }

    fn map_bar(&mut self, m: &Mapping, dma_buf: &File, offset: u64) -> io::Result<()> {
        self.record(Op::MapBar {
            iova: m.iova,
            len: m.len,
            fd: dma_buf.as_raw_fd(),
            offset,
            perm: m.perm,
        })
    }
}

const LOW: u64 = 0x10000;
const HIGH: u64 = 0x10_0000;

/// RAM at 0 and `HIGH`, `LOW` bytes each, as one function's DMA sees it.
fn setup() -> (Memory, Recorder) {
    let ram = guest_ram::shared(&[0..LOW, HIGH..HIGH + LOW]).unwrap();
    let rec = Recorder::default();
    let r = Requester::new(ram, Some(Box::new(rec.clone()))).unwrap();
    (Memory::new(r), rec)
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
fn a_function_reaches_all_ram_or_is_not_made() {
    let ram = guest_ram::shared(&[0..LOW, HIGH..HIGH + LOW]).unwrap();
    let rec = Recorder::default();
    rec.fail(|op| matches!(op, Op::Map { iova: HIGH, .. }));
    let failed = Requester::new(ram, Some(Box::new(rec))).unwrap_err();
    assert_eq!(failed.kind(), io::ErrorKind::OutOfMemory);
}

#[test]
fn only_what_was_mapped_is_unmapped() {
    let (mem, rec) = setup();
    rec.take();
    let r = mem.iommu();
    rec.fail(|op| matches!(op, Op::Map { iova: 0x1000, .. }));
    r.set([
        map(0x1000, 0x1000, 0, Permissions::Read),
        map(0x3000, 0x1000, 0, Permissions::Read),
    ]);
    rec.take();
    r.set([]);
    let unmapped = Op::Unmap {
        iova: 0x3000,
        len: 0x1000,
    };
    assert_eq!(rec.take(), [unmapped]);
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

    r.unmap(0x4000_0000).unwrap();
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

/// The device goes on using what an invalidation finds as it was.
#[test]
fn an_invalidation_tells_a_mapper_only_what_changed() {
    let (mem, rec) = setup();
    rec.take();
    let tables = Pages(Arc::new(Mutex::new(vec![0, 1, 3])));
    mem.iommu().follow(Box::new(tables.clone()));
    let page = |n: u64| n * 0x1000;
    let (len, perm) = (0x1000, Permissions::ReadWrite);
    let mapped = |n| Op::Map {
        iova: page(n),
        len,
        offset: 0,
        perm,
    };
    let ram = [0, HIGH].map(|iova| Op::Unmap { iova, len: LOW });
    assert_eq!(rec.take(), [&ram[..], &[0, 1, 3].map(mapped)].concat());

    *tables.0.lock().unwrap() = vec![2, 3];
    mem.iommu().invalidate(&(page(1)..page(4)));
    let unmapped = Op::Unmap { iova: page(1), len };
    assert_eq!(rec.take(), [unmapped, mapped(2)]);
    let reads = |n| mem.read_obj::<u8>(GuestAddress(page(n))).is_ok();
    assert!(reads(0), "outside the range");
    assert!(!reads(1));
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
    r.unmap(0).unwrap();
    assert!(!reaches(0) && reaches(HIGH));
    r.bypass();
    r.map(page).unwrap();
    assert!(reaches(page.iova));
    r.bypass();
    assert!(reaches(0) && !reaches(page.iova));
    r.follow(Box::new(Pages::default()));
    assert!(!reaches(0));
}

/// A change waits for the I/O begun before it, and for no other.
#[test]
fn taking_a_mapping_away_waits_for_io_in_flight() {
    let (mem, _) = setup();
    let page = |n: u64| map(n * 0x1000, 0x1000, 0, Permissions::ReadWrite);
    mem.iommu().set([page(0), page(1), page(2)]);
    let changes: [fn(&Requester); 3] = [|r| r.unmap(0).unwrap(), |r| r.set([]), Requester::bypass];
    for change in changes {
        let before = mem.begin();
        mem.iommu().map(page(3)).unwrap();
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
    let mem = memory(guest_ram::shared(std::slice::from_ref(&(0..0x10000))).unwrap());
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

/// 64 KiB of a BAR at `gpa`.
fn bar_at(gpa: u64) -> BarMemory {
    BarMemory {
        gpa,
        len: BAR_LEN,
        dma_buf: Arc::new(File::open("/dev/null").unwrap()),
        epoch: 0,
    }
}

const BAR_LEN: u64 = 0x1_0000;
const BAR: u64 = 0xc000_0000;

/// `b` mapped whole at its own address.
fn mapped(b: &BarMemory) -> Op {
    Op::MapBar {
        iova: b.gpa,
        len: b.len,
        fd: b.dma_buf.as_raw_fd(),
        offset: 0,
        perm: Permissions::ReadWrite,
    }
}

const fn unmapped(b: &BarMemory) -> Op {
    Op::Unmap {
        iova: b.gpa,
        len: b.len,
    }
}

#[test]
fn a_function_that_bypasses_reaches_bars_where_they_are() {
    let (mem, rec) = setup();
    rec.take();
    let r = mem.iommu();
    let (a, b) = (bar_at(BAR), bar_at(BAR + BAR_LEN));
    r.reach_bars(vec![a.clone(), b.clone()]);
    assert_eq!(rec.take(), [mapped(&a), mapped(&b)]);
    r.reach_bars(vec![b.clone(), a.clone()]);
    assert_eq!(rec.take().len(), 0, "the same");
    assert!(
        mem.read_obj::<u8>(GuestAddress(BAR)).is_err(),
        "not the VMM"
    );

    let moved = BarMemory {
        gpa: BAR + 4 * BAR_LEN,
        ..a.clone()
    };
    r.reach_bars(vec![moved.clone(), b.clone()]);
    assert_eq!(rec.take(), [unmapped(&a), mapped(&moved)]);
    r.reach_bars(vec![b.clone()]);
    assert_eq!(rec.take(), [unmapped(&moved)]);

    r.set([]);
    assert_eq!(rec.take().last(), Some(&unmapped(&b)), "behind an IOMMU");
    r.reach_bars(vec![a.clone()]);
    assert_eq!(rec.take(), [], "which maps none");
    r.bypass();
    assert_eq!(rec.take().last(), Some(&mapped(&a)));
}

/// Each time with the old mapping gone first, though none has moved.
#[test]
fn a_bar_is_mapped_again_once_its_mappings_are_dead() {
    let (mem, rec) = setup();
    rec.take();
    let r = mem.iommu();
    let before = bar_at(BAR);
    let reset = BarMemory {
        epoch: 1,
        ..before.clone()
    };
    let another = bar_at(BAR);
    r.reach_bars(vec![before.clone()]);
    r.reach_bars(vec![reset.clone()]);
    r.reach_bars(vec![another.clone()]);
    assert_eq!(
        rec.take(),
        [
            mapped(&before),
            unmapped(&before),
            mapped(&reset),
            unmapped(&reset),
            mapped(&another),
        ]
    );
}

#[test]
fn behind_an_iommu_a_function_reaches_what_is_mapped_of_a_bar() {
    let (mem, rec) = setup();
    let r = mem.iommu();
    r.set([
        map(0x1000, 0x2000, BAR + 0x3000, Permissions::Write),
        map(0x4000, 0x2000, BAR + BAR_LEN - 0x1000, Permissions::Read),
        map(0x6000, 0x1000, BAR, Permissions::No),
    ]);
    rec.take();
    let b = bar_at(BAR);
    let mapped = Op::MapBar {
        iova: 0x1000,
        len: 0x2000,
        fd: b.dma_buf.as_raw_fd(),
        offset: 0x3000,
        perm: Permissions::Write,
    };
    let unmapped = Op::Unmap {
        iova: 0x1000,
        len: 0x2000,
    };
    r.reach_bars(vec![b.clone()]);
    assert_eq!(rec.take(), [mapped], "neither past its end nor no access");
    r.reach_bars(Vec::new());
    assert_eq!(rec.take(), [unmapped]);
    r.unmap(0x1000).unwrap();
    assert_eq!(rec.take(), [], "gone already");
    r.reach_bars(vec![b]);
    r.map(map(0x1000, 0x2000, BAR + 0x3000, Permissions::Write))
        .unwrap();
    assert_eq!(rec.take(), [mapped]);
    r.unmap(0x1000).unwrap();
    assert_eq!(rec.take(), [unmapped]);
}

/// As a guest may place them.
#[test]
fn a_bar_over_ram_or_another_is_not_reached() {
    let (mem, rec) = setup();
    rec.take();
    let first = bar_at(BAR);
    mem.iommu().reach_bars(vec![
        bar_at(LOW - 0x1000),
        first.clone(),
        bar_at(BAR + 0x1000),
        bar_at(BAR - 0x1000),
    ]);
    assert_eq!(rec.take(), [mapped(&first)]);
}

const BLOCK: u64 = 0x4000;
/// A hot-plug region of 4 blocks.
const REGION: Range<u64> = HIGH..HIGH + 4 * BLOCK;

const fn blocks(range: Range<u64>) -> Range<u64> {
    HIGH + range.start * BLOCK..HIGH + range.end * BLOCK
}

/// As `setup`, but the RAM at `HIGH` is in blocks.
fn setup_blocks() -> (Ram, Memory, Recorder) {
    let all = guest_ram::shared(&[0..LOW, REGION]).unwrap();
    let ram = Ram::with_hotplug(all, REGION, BLOCK);
    let rec = Recorder::default();
    let r = Requester::new(&ram, Some(Box::new(rec.clone()))).unwrap();
    (ram, Memory::new(r), rec)
}

/// The mapping of the `len` bytes at `gpa`, in the region, at `iova`.
fn block_mapped(iova: u64, len: u64, gpa: u64) -> Op {
    Op::Map {
        iova,
        len,
        offset: gpa - HIGH + LOW,
        perm: Permissions::ReadWrite,
    }
}

fn reaches(mem: &Memory, at: u64) -> bool {
    let io = mem.begin();
    let at = GuestAddress(at);
    let reached = match mem.during(&io) {
        View::Ram(m) => m.read_obj::<u8>(at).is_ok(),
        View::Translated(m) => m.read_obj::<u8>(at).is_ok(),
    };
    assert_eq!(mem.read_obj::<u8>(at).is_ok(), reached);
    reached
}

#[test]
fn a_function_reaches_only_the_blocks_plugged_in() {
    let (ram, mem, rec) = setup_blocks();
    let low = Op::Map {
        iova: 0,
        len: LOW,
        offset: 0,
        perm: Permissions::ReadWrite,
    };
    assert_eq!(rec.take(), [low]);
    assert!(reaches(&mem, 0) && !reaches(&mem, HIGH));

    ram.plug(&blocks(1..3)).unwrap();
    let mapped = [1, 2].map(|n| block_mapped(HIGH + n * BLOCK, BLOCK, HIGH + n * BLOCK));
    assert_eq!(rec.take(), mapped);
    assert_eq!(
        (ram.plugged(), ram.plugged_in(&blocks(0..2))),
        (2 * BLOCK, BLOCK)
    );
    let at = |n| HIGH + n * BLOCK;
    assert_eq!(
        [0, 1, 2, 3].map(|n| reaches(&mem, at(n))),
        [false, true, true, false]
    );
    mem.write_obj(7_u64, GuestAddress(at(2) - 4)).unwrap();
    assert!(mem.write_obj(7_u64, GuestAddress(at(3) - 4)).is_err());

    // One that comes later reaches the same.
    let late = Recorder::default();
    let r = Requester::new(&ram, Some(Box::new(late.clone()))).unwrap();
    let late_mem = Memory::new(r);
    assert_eq!(late.take()[1..], mapped);

    ram.unplug(&blocks(1..2)).unwrap();
    let unmapped = Op::Unmap {
        iova: at(1),
        len: BLOCK,
    };
    assert_eq!((rec.take(), late.take()), (vec![unmapped], vec![unmapped]));
    for mem in [mem, late_mem] {
        assert_eq!([1, 2].map(|n| reaches(&mem, at(n))), [false, true]);
    }
    assert!(ram.plug(&blocks(2..4)).is_err(), "one is");
    assert!(ram.unplug(&blocks(1..3)).is_err(), "one is not");
}

/// The mapping stays the IOMMU's to take away, and works again once the
/// memory is back.
#[test]
fn an_iommus_mapping_is_of_what_is_plugged_in() {
    let (ram, mem, rec) = setup_blocks();
    ram.plug(&blocks(0..2)).unwrap();
    let r = mem.iommu();
    let half = BLOCK / 2;
    let m = map(0x1000, 2 * BLOCK, HIGH + half, Permissions::ReadWrite);
    rec.take();
    r.set([m, map(0x40_0000, 0x1000, 0, Permissions::ReadWrite)]);
    let second = block_mapped(0x1000 + half, BLOCK, HIGH + BLOCK);
    assert_eq!(
        rec.take()[3..5],
        [block_mapped(0x1000, half, HIGH + half), second]
    );

    ram.unplug(&blocks(1..2)).unwrap();
    let unmapped = Op::Unmap {
        iova: 0x1000 + half,
        len: BLOCK,
    };
    assert_eq!(rec.take(), [unmapped]);
    let parts = [0x1000, 0x1000 + half, 0x1000 + half + BLOCK, 0x40_0000];
    assert_eq!(
        parts.map(|at| reaches(&mem, at)),
        [true, false, false, true]
    );
    ram.plug(&blocks(1..2)).unwrap();
    assert_eq!(rec.take(), [second]);
    assert_eq!(parts.map(|at| reaches(&mem, at)), [true, true, false, true]);

    r.unmap(0x1000).unwrap();
    assert_eq!(rec.take().len(), 2);
    assert_eq!(
        parts.map(|at| reaches(&mem, at)),
        [false, false, false, true]
    );
    ram.unplug(&blocks(0..2)).unwrap();
    assert_eq!(rec.take(), [], "nowhere mapped");
    r.map(map(0x1000, 0x1000, HIGH, Permissions::Read)).unwrap();
    assert_eq!(rec.take(), [], "nothing there");
}

/// Memory next to the region may be contiguous with it.
#[test]
fn a_mapping_may_begin_below_the_blocks() {
    let all = guest_ram::shared(&[0..LOW, LOW..LOW + BLOCK]).unwrap();
    let ram = Ram::with_hotplug(all, LOW..LOW + BLOCK, BLOCK);
    let rec = Recorder::default();
    let r = Requester::new(&ram, Some(Box::new(rec.clone()))).unwrap();
    let mem = Memory::new(r);
    let m = map(0x10_0000, 0x2000, LOW - 0x1000, Permissions::ReadWrite);
    mem.iommu().set([m]);
    ram.plug(&(LOW..LOW + BLOCK)).unwrap();
    let mapped = |iova, offset| Op::Map {
        iova,
        len: 0x1000,
        offset,
        perm: Permissions::ReadWrite,
    };
    assert_eq!(
        rec.take()[2..],
        [mapped(0x10_0000, LOW - 0x1000), mapped(0x10_1000, LOW)]
    );
    assert!(reaches(&mem, 0x10_0fff) && reaches(&mem, 0x10_1000));
}

#[test]
fn a_block_is_plugged_in_for_all_functions_or_none() {
    let (ram, mem, rec) = setup_blocks();
    let other = Recorder::default();
    let r = Requester::new(&ram, Some(Box::new(other.clone()))).unwrap();
    let other_mem = Memory::new(r);
    rec.take();
    other.take();
    other.fail(|op| matches!(op, Op::Map { iova, .. } if *iova == HIGH + BLOCK));
    let failed = ram.plug(&blocks(0..3)).unwrap_err();
    assert_eq!(failed.kind(), io::ErrorKind::OutOfMemory);
    assert_eq!((rec.take().len(), other.take().len()), (6, 2), "undone");
    assert!(!reaches(&mem, HIGH) && !reaches(&other_mem, HIGH));
    assert_eq!(ram.plugged(), 0);
    other.fail(|_| false);
    ram.plug(&blocks(0..3)).unwrap();
}

/// Its pages would no longer be the guest's, were they given back.
#[test]
fn a_block_that_a_device_may_still_reach_stays() {
    let (ram, mem, rec) = setup_blocks();
    ram.plug(&blocks(0..2)).unwrap();
    rec.take();
    let fails: Fails = |op| matches!(op, Op::Unmap { iova, .. } if *iova == HIGH + BLOCK);
    rec.fail(fails);
    ram.unplug(&blocks(0..2)).unwrap_err();
    let first = Op::Unmap {
        iova: HIGH,
        len: BLOCK,
    };
    assert_eq!(
        rec.take(),
        [first, block_mapped(HIGH, BLOCK, HIGH)],
        "undone"
    );
    assert!(reaches(&mem, HIGH) && reaches(&mem, HIGH + BLOCK));
    assert_eq!(ram.plugged(), 2 * BLOCK);

    // Even when the IOMMU no longer maps it.
    mem.iommu().set([]);
    assert!(!reaches(&mem, HIGH + BLOCK));
    ram.unplug(&blocks(1..2)).unwrap_err();
    rec.fail(|_| false);
    ram.unplug(&blocks(0..2)).unwrap();
}

#[test]
fn unplugging_waits_for_io_in_flight() {
    let (ram, mem, _) = setup_blocks();
    ram.plug(&blocks(0..1)).unwrap();
    let io = mem.begin();
    let done = AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            ram.unplug(&blocks(0..1)).unwrap();
            done.store(true, Ordering::Release);
        });
        while reaches_now(&mem, HIGH) {
            std::hint::spin_loop();
        }
        assert!(!done.load(Ordering::Acquire), "it is in flight");
        drop(io);
    });
}

/// By one access.
fn reaches_now(mem: &Memory, at: u64) -> bool {
    mem.read_obj::<u8>(GuestAddress(at)).is_ok()
}

#[test]
fn a_mapping_the_mapper_fails_to_add_is_not_there() {
    let (ram, mem, rec) = setup_blocks();
    ram.plug(&blocks(0..2)).unwrap();
    let r = mem.iommu();
    r.set([]);
    rec.take();
    // In parts, of which the second fails.
    let m = map(0x1000, 2 * BLOCK, HIGH, Permissions::ReadWrite);
    rec.fail(|op| matches!(op, Op::Map { iova, .. } if *iova == 0x1000 + BLOCK));
    assert_eq!(r.map(m).unwrap_err().kind(), io::ErrorKind::OutOfMemory);
    let first = Op::Unmap {
        iova: 0x1000,
        len: BLOCK,
    };
    assert_eq!(rec.take()[1..], [first]);
    assert!(!reaches(&mem, 0x1000));
    rec.fail(|_| false);
    r.map(m).unwrap();
    assert!(reaches(&mem, 0x1000));
}

/// The guest would else give its pages to something else.
#[test]
fn a_mapping_the_mapper_fails_to_remove_stays() {
    let (mem, rec) = setup();
    let r = mem.iommu();
    r.set([map(0x1000, 0x1000, 0, Permissions::ReadWrite)]);
    rec.fail(|op| matches!(op, Op::Unmap { .. }));
    r.unmap(0x1000).unwrap_err();
    assert!(reaches(&mem, 0x1000));
    rec.fail(|_| false);
    rec.take();
    r.unmap(0x1000).unwrap();
    assert_eq!(rec.take().len(), 1);
    assert!(!reaches(&mem, 0x1000));
    r.unmap(0x1000).unwrap();
}
