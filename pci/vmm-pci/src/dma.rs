//! What each function reaches by DMA: all of guest RAM, until an IOMMU
//! attaches the function to a domain and it reaches that domain's mappings.
//!
//! With Address Translation Services, the IOMMU also gives the function
//! those mappings to cache, and it reaches guest RAM by the translated
//! addresses.

use log::{debug, warn};
use std::collections::BTreeMap;
use std::fmt;
use std::fs::File;
use std::io;
use std::iter::FusedIterator;
use std::ops::Range;
use std::os::fd::FromRawFd;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock, RwLockReadGuard, Weak};
use vm_memory::guest_memory::GuestMemorySliceIterator;
use vm_memory::iommu::{self, IotlbIterator, IovaRange};
use vm_memory::{
    Address, FileOffset, GuestAddress, GuestMemory, GuestMemoryBackend, GuestMemoryMmap,
    GuestMemoryRegion, GuestMemoryResult, IommuMemory, Iotlb, Permissions,
};

/// Guest memory at the addresses one function's DMA uses.
#[derive(Clone, Debug)]
pub struct Memory {
    translated: IommuMemory<GuestMemoryMmap, Requester>,
    readers: Arc<Readers>,
}

impl Memory {
    pub fn new(ram: &GuestMemoryMmap, requester: Requester) -> Self {
        let translated = IommuMemory::new(ram.clone(), requester, true, ());
        let readers = translated.iommu().readers();
        Self {
            translated,
            readers,
        }
    }

    /// The same memory for another thread, whose I/O does not contend with
    /// this one's.
    #[must_use]
    pub fn for_thread(&self) -> Self {
        Self {
            readers: self.iommu().readers(),
            ..self.clone()
        }
    }

    pub fn iommu(&self) -> &Arc<Requester> {
        self.translated.iommu()
    }

    /// Begins I/O that keeps the host's addresses of what it looks up.
    pub fn begin(&self) -> InFlight {
        let mut epochs = self.readers.epochs.lock().unwrap();
        let epoch = epochs.now;
        epochs.count[parity(epoch)] += 1;
        drop(epochs);
        InFlight {
            readers: Arc::clone(&self.readers),
            epoch,
        }
    }

    /// The memory for as long as `io`, which this began: many accesses then
    /// cost one beginning.
    ///
    /// # Panics
    ///
    /// If another `Memory` began `io`.
    pub fn during<'a>(&'a self, io: &'a InFlight) -> View<'a> {
        assert!(Arc::ptr_eq(&self.readers, &io.readers), "I/O of another");
        if self.bypasses() {
            View::Ram(&self.iommu().ram)
        } else {
            View::Translated(&self.translated)
        }
    }

    fn bypasses(&self) -> bool {
        self.iommu().bypass.load(Ordering::Acquire)
    }
}

impl GuestMemory for Memory {
    type PhysicalMemory = GuestMemoryMmap;
    type Bitmap = ();

    fn check_range(&self, addr: GuestAddress, count: usize, access: Permissions) -> bool {
        if self.bypasses() {
            GuestMemory::check_range(&self.iommu().ram, addr, count, access)
        } else {
            self.translated.check_range(addr, count, access)
        }
    }

    fn get_slices(
        &self,
        addr: GuestAddress,
        count: usize,
        access: Permissions,
    ) -> GuestMemoryResult<impl GuestMemorySliceIterator<'_, ()>> {
        let io = self.bypasses().then(|| self.begin());
        // Looked at again once begun, for a change waits only from then on.
        let io = io.filter(|_| self.bypasses());
        let slices = if io.is_some() {
            let ram = &self.iommu().ram;
            Either::Ram(GuestMemory::get_slices(ram, addr, count, access)?)
        } else {
            Either::Translated(self.translated.get_slices(addr, count, access)?)
        };
        Ok(Slices { slices, _io: io })
    }
}

/// What a function's accesses reach while some I/O is in flight. Each case
/// is a type of its own, for its accesses to be compiled apart: those to RAM
/// then cost a fifth.
#[derive(Clone, Copy, Debug)]
pub enum View<'a> {
    /// The function bypasses the IOMMU.
    Ram(&'a GuestMemoryMmap),
    Translated(&'a IommuMemory<GuestMemoryMmap, Requester>),
}

/// Slices of RAM, or translated ones.
enum Either<R, T> {
    Ram(R),
    Translated(T),
}

impl<R: Iterator, T: Iterator<Item = R::Item>> Iterator for Either<R, T> {
    type Item = R::Item;

    fn next(&mut self) -> Option<R::Item> {
        match self {
            Self::Ram(r) => r.next(),
            Self::Translated(t) => t.next(),
        }
    }
}

impl<R: FusedIterator, T: FusedIterator<Item = R::Item>> FusedIterator for Either<R, T> {}

impl<'a, R, T> GuestMemorySliceIterator<'a, ()> for Either<R, T>
where
    R: GuestMemorySliceIterator<'a, ()>,
    T: GuestMemorySliceIterator<'a, ()>,
{
}

/// The host's memory behind an access: while the IOMMU translates it,
/// `slices` holds the IOTLB, and otherwise it is I/O in flight.
struct Slices<I> {
    slices: I,
    _io: Option<InFlight>,
}

impl<I: Iterator> Iterator for Slices<I> {
    type Item = I::Item;

    fn next(&mut self) -> Option<I::Item> {
        self.slices.next()
    }
}

impl<I: FusedIterator> FusedIterator for Slices<I> {}

impl<'a, I: GuestMemorySliceIterator<'a, ()>> GuestMemorySliceIterator<'a, ()> for Slices<I> {}

/// I/O that has begun: until this drops, no change that takes a mapping
/// away returns, so what the I/O looked up stays the function's to reach.
///
/// It is a read-side critical section of sleepable RCU (SRCU), as Linux has
/// it, and such a change waits for a grace period: for the I/O that began
/// before it, however much begins meanwhile. Unlike a lock's, sections nest
/// while a change waits, and may end on another thread.
#[derive(Debug)]
pub struct InFlight {
    readers: Arc<Readers>,
    epoch: u64,
}

impl InFlight {
    /// Changes when a mapping is taken away: what was looked up in another
    /// epoch may no longer be the function's to reach.
    pub const fn epoch(&self) -> u64 {
        self.epoch
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        let mut epochs = self.readers.epochs.lock().unwrap();
        let count = &mut epochs.count[parity(self.epoch)];
        *count -= 1;
        // A change waits for this epoch only once it has begun the next.
        if *count == 0 && epochs.now != self.epoch {
            self.readers.drained.notify_all();
        }
    }
}

const fn parity(epoch: u64) -> usize {
    (epoch % 2) as usize
}

/// The I/O in flight through one `Memory`, on cache lines of its own.
#[derive(Debug, Default)]
#[repr(align(128))]
struct Readers {
    epochs: Mutex<Epochs>,
    /// No I/O of some epoch is left.
    drained: Condvar,
}

#[derive(Debug, Default)]
struct Epochs {
    now: u64,
    /// How much I/O began in this epoch and the one before, by parity.
    count: [usize; 2],
}

impl Readers {
    /// Waits for the I/O that has begun. Not for two changes at once: the
    /// epoch before this one is to have none left.
    fn synchronize(&self) {
        let mut epochs = self.epochs.lock().unwrap();
        let before = parity(epochs.now);
        epochs.now += 1;
        drop(self.drained.wait_while(epochs, |e| e.count[before] > 0));
    }
}

/// For a device whose DMA the VMM does.
pub fn memory(ram: &GuestMemoryMmap) -> Memory {
    Memory::new(ram, Requester::new(ram.clone(), None))
}

/// The most mappings an IOMMU gives a function of a guest with `ram`:
/// enough for each 4 KiB page twice. The driver's tables, which the VMM
/// keeps a copy of, may ask for 2^36.
pub fn mappings_max(ram: &GuestMemoryMmap) -> usize {
    let bytes: u64 = ram.iter().map(GuestMemoryRegion::len).sum();
    (bytes / 4096 * 2).max(1 << 16) as usize
}

/// Device addresses `iova..iova + len` at guest physical `gpa`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mapping {
    pub iova: u64,
    pub len: u64,
    pub gpa: u64,
    pub perm: Permissions,
}

/// Where a device that does its own DMA, such as a vfio-user server, hears
/// of mappings: as offsets into the file behind guest RAM.
pub trait Mapper: Send + fmt::Debug {
    fn map(&mut self, m: &Mapping, file: &File, offset: u64) -> io::Result<()>;
    fn unmap(&mut self, iova: u64, len: u64) -> io::Result<()>;
}

/// An IOMMU's tables, for a function whose translations it looks up as the
/// function needs them.
pub trait Walker: Send + fmt::Debug {
    /// What the tables map in `range`, to be cached until invalidated.
    fn walk(&self, range: &Range<u64>) -> Translations;
    /// Whether the function may use Address Translation Services.
    fn ats(&self) -> bool;
}

/// What a `Walker` finds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Translations {
    /// The function reaches guest RAM at its own addresses.
    Bypass,
    /// These alone, in the range asked for.
    Mappings(Vec<Mapping>),
}

/// A function's Address Translation Cache.
pub trait DeviceTlb: Send + Sync + fmt::Debug {
    /// Has `function` drop the translations it caches of the `size` bytes
    /// at `addr`, a naturally aligned power of 2; returns once it has.
    fn invalidate(&self, function: crate::Bdf, addr: u64, size: u64) -> io::Result<()>;
}

/// A function as a bus master.
#[derive(Debug)]
pub struct Requester {
    ram: GuestMemoryMmap,
    iotlb: RwLock<Iotlb>,
    state: Mutex<State>,
    /// The mappings are those of `bypass`; changes with `state` locked.
    bypass: AtomicBool,
    ats: AtomicBool,
    device_tlb: Option<Box<dyn DeviceTlb>>,
    mappings_max: usize,
    /// Held for a whole change, `state` only while it changes mappings: I/O
    /// the change waits for may need `state` to look up more.
    changing: Mutex<()>,
    /// Those of every `Memory` of the function.
    readers: Mutex<Vec<Weak<Readers>>>,
    refused: AtomicU64,
}

#[derive(Debug)]
struct State {
    mappings: BTreeMap<u64, Mapping>,
    mapper: Option<Box<dyn Mapper>>,
    /// Where to look up what `mappings` lacks, if it is only a cache.
    walker: Option<Box<dyn Walker>>,
}

impl Requester {
    pub fn new(ram: GuestMemoryMmap, mapper: Option<Box<dyn Mapper>>) -> Self {
        let r = Self {
            mappings_max: mappings_max(&ram),
            ram,
            iotlb: RwLock::default(),
            state: Mutex::new(State {
                mappings: BTreeMap::new(),
                mapper,
                walker: None,
            }),
            bypass: AtomicBool::new(false),
            ats: AtomicBool::new(false),
            device_tlb: None,
            changing: Mutex::default(),
            readers: Mutex::default(),
            refused: AtomicU64::new(0),
        };
        r.bypass();
        r
    }

    /// With an Address Translation Cache, which `invalidate_device_tlb`
    /// reaches.
    #[must_use]
    pub fn with_device_tlb(mut self, tlb: Box<dyn DeviceTlb>) -> Self {
        self.device_tlb = Some(tlb);
        self
    }

    /// How many of the function's accesses through the VMM had no mapping
    /// that allowed them.
    pub fn refused(&self) -> u64 {
        self.refused.load(Ordering::Relaxed)
    }

    /// Lets the function, or stops it, asking for each `translation` and
    /// reaching guest RAM by what it gets.
    pub fn set_ats(&self, on: bool) {
        self.ats.store(on, Ordering::Release);
    }

    pub fn ats(&self) -> bool {
        let s = self.state.lock().unwrap();
        (s.walker.as_ref()).map_or_else(|| self.ats.load(Ordering::Acquire), |w| w.ats())
    }

    /// The guest physical page that the page at `iova` maps to, and its
    /// permissions; None if it is not mapped.
    pub fn translation(&self, iova: u64) -> Option<(u64, Permissions)> {
        let page = iova & !0xfff;
        let mut s = self.state.lock().unwrap();
        let cached = |s: &State| {
            let (_, m) = s.mappings.range(..=page).next_back()?;
            (page - m.iova < m.len).then(|| (m.gpa + (page - m.iova), m.perm))
        };
        cached(&s).or_else(|| {
            self.walk(&mut s, &(page..page.saturating_add(1)));
            cached(&s)
        })
    }

    /// Has the function reach what `walker` finds, and forget what it did
    /// before. For a function without a `Mapper`, which is told of mappings
    /// before it uses them.
    pub fn follow(&self, walker: Box<dyn Walker>) {
        self.change(|s| {
            self.bypass.store(false, Ordering::Release);
            s.walker = Some(walker);
            self.forget(s, &(0..u64::MAX));
            true
        });
    }

    /// Forgets what the walker found in `range`.
    pub fn invalidate(&self, range: &Range<u64>) {
        self.change(|s| {
            let translates = !self.bypass.load(Ordering::Acquire);
            if translates {
                self.forget(s, range);
            }
            // Even if it forgot nothing: `walk` may have, and does not wait.
            translates
        });
    }

    /// Has `f` change the mappings, and if it says it took any away, waits
    /// for the I/O that may have looked them up.
    fn change(&self, f: impl FnOnce(&mut State) -> bool) {
        let changing = self.changing.lock().unwrap();
        let removed = f(&mut self.state.lock().unwrap());
        if removed {
            self.synchronize(&changing);
        }
    }

    fn forget(&self, s: &mut State, range: &Range<u64>) {
        if s.mapper.is_none() && *range == (0..u64::MAX) {
            s.mappings.clear();
            self.iotlb.write().unwrap().invalidate_all();
        } else {
            self.replace(s, range, []);
        }
    }

    /// Caches what the walker, if there is one, finds in `range`. With `s`
    /// locked, no invalidation comes between its reading the tables and
    /// this keeping what they said. The caller may have I/O in flight, so
    /// this cannot wait for any: the driver's next invalidation does.
    fn walk(&self, s: &mut State, range: &Range<u64>) {
        let Some(walker) = &s.walker else {
            return;
        };
        match walker.walk(range) {
            Translations::Bypass => {
                self.replace(s, &(0..u64::MAX), self.identity());
                self.bypass.store(true, Ordering::Release);
            }
            Translations::Mappings(m) => {
                if s.mappings.len() + m.len() > self.mappings_max {
                    self.forget(s, &(0..u64::MAX));
                }
                self.replace(s, range, m);
            }
        }
    }

    fn identity(&self) -> impl Iterator<Item = Mapping> {
        self.ram.iter().map(|r| Mapping {
            iova: r.start_addr().0,
            len: r.len(),
            gpa: r.start_addr().0,
            perm: Permissions::ReadWrite,
        })
    }

    /// Has the function's Address Translation Cache, if it has one, drop
    /// what it caches of the `size` bytes at `addr`.
    pub fn invalidate_device_tlb(
        &self,
        function: crate::Bdf,
        addr: u64,
        size: u64,
    ) -> io::Result<()> {
        self.device_tlb
            .as_ref()
            .map_or(Ok(()), |tlb| tlb.invalidate(function, addr, size))
    }

    /// Reaches guest RAM at its own addresses.
    pub fn bypass(&self) {
        self.change(|s| {
            s.walker = None;
            let removed = self.replace(s, &(0..u64::MAX), self.identity());
            self.bypass.store(true, Ordering::Release);
            removed
        });
    }

    /// Replaces every mapping with `mappings`.
    pub fn set<I: IntoIterator<Item = Mapping>>(&self, mappings: I) {
        self.update(&(0..u64::MAX), mappings);
    }

    /// Replaces the mappings that overlap `range` with `mappings`, which
    /// overlap it and not one another; a mapping in both stays as it is, and
    /// those past `mappings_max` are left out.
    pub fn update<I: IntoIterator<Item = Mapping>>(&self, range: &Range<u64>, mappings: I) {
        self.change(|s| {
            self.bypass.store(false, Ordering::Release);
            s.walker = None;
            self.replace(s, range, mappings)
        });
    }

    /// Whether it took any mapping away. Also takes those that overlap
    /// `mappings` outside `range`, as a large page may, so that none ever
    /// overlap.
    fn replace<I: IntoIterator<Item = Mapping>>(
        &self,
        s: &mut State,
        range: &Range<u64>,
        mappings: I,
    ) -> bool {
        let now: BTreeMap<u64, Mapping> = mappings.into_iter().map(|m| (m.iova, m)).collect();
        let start = now
            .values()
            .next()
            .map_or(range.start, |m| m.iova.min(range.start));
        let end = (now.values().next_back()).map_or(range.end, |m| range.end.max(m.iova + m.len));
        let before =
            (s.mappings.range(..start).next_back()).filter(|(_, m)| m.iova + m.len > start);
        let stale: Vec<u64> = (before.into_iter())
            .chain(s.mappings.range(start..end))
            .filter(|&(iova, m)| now.get(iova) != Some(m))
            .map(|(&iova, _)| iova)
            .collect();
        for iova in &stale {
            if let Some(m) = s.mappings.remove(iova) {
                self.remove(s, &m);
            }
        }
        for m in now.into_values() {
            if s.mappings.contains_key(&m.iova) {
                continue;
            }
            if s.mappings.len() >= self.mappings_max {
                warn!("DMA: more than {} mappings", self.mappings_max);
                break;
            }
            self.add(s, m);
        }
        !stale.is_empty()
    }

    pub fn map(&self, m: Mapping) {
        self.change(|s| {
            self.bypass.store(false, Ordering::Release);
            self.add(s, m);
            false
        });
    }

    /// Removes the mapping that starts at `iova`.
    pub fn unmap(&self, iova: u64) {
        self.change(|s| {
            self.bypass.store(false, Ordering::Release);
            let m = s.mappings.remove(&iova);
            if let Some(m) = &m {
                self.remove(s, m);
            }
            m.is_some()
        });
    }

    fn readers(&self) -> Arc<Readers> {
        let new = Arc::default();
        let mut readers = self.readers.lock().unwrap();
        readers.retain(|r| r.strong_count() > 0);
        readers.push(Arc::downgrade(&new));
        new
    }

    /// Waits for the I/O that may have looked up a mapping since removed.
    /// For one change at a time.
    fn synchronize(&self, _changing: &MutexGuard<'_, ()>) {
        let readers = self.readers.lock().unwrap().clone();
        for r in readers.iter().filter_map(Weak::upgrade) {
            r.synchronize();
        }
    }

    fn add(&self, s: &mut State, m: Mapping) {
        let mut iotlb = self.iotlb.write().unwrap();
        // Only the length overflows, and IOVAs end within 64 bits.
        drop(iotlb.set_mapping(
            GuestAddress(m.iova),
            GuestAddress(m.gpa),
            m.len as usize,
            m.perm,
        ));
        drop(iotlb);
        if let Some(mapper) = &mut s.mapper
            && m.perm != Permissions::No
        {
            match self.backing(&m) {
                Some((file, offset)) => {
                    if let Err(e) = mapper.map(&m, file, offset) {
                        warn!("DMA map {m:x?}: {e}");
                    }
                }
                None => warn!("DMA map {m:x?}: not guest RAM"),
            }
        }
        s.mappings.insert(m.iova, m);
    }

    fn remove(&self, s: &mut State, m: &Mapping) {
        let range = GuestAddress(m.iova);
        self.iotlb
            .write()
            .unwrap()
            .invalidate_mapping(range, m.len as usize);
        if let Some(mapper) = &mut s.mapper
            && m.perm != Permissions::No
            && self.backing(m).is_some()
            && let Err(e) = mapper.unmap(m.iova, m.len)
        {
            warn!("DMA unmap {m:x?}: {e}");
        }
    }

    /// The file and offset behind the guest RAM `m` maps, if it is RAM.
    fn backing(&self, m: &Mapping) -> Option<(&File, u64)> {
        let r = self.ram.find_region(GuestAddress(m.gpa))?;
        let at = m.gpa - r.start_addr().0;
        let f = r.file_offset()?;
        (at + m.len <= r.len()).then(|| (f.file(), f.start() + at))
    }
}

impl vm_memory::Iommu for Requester {
    type IotlbGuard<'a> = RwLockReadGuard<'a, Iotlb>;

    fn translate(
        &self,
        iova: GuestAddress,
        length: usize,
        access: Permissions,
    ) -> Result<IotlbIterator<Self::IotlbGuard<'_>>, iommu::Error> {
        let failed = || {
            self.refused.fetch_add(1, Ordering::Relaxed);
            iommu::Error::CannotResolve {
                iova_range: IovaRange { base: iova, length },
                reason: format!("not mapped for {access:?}"),
            }
        };
        // `lookup` takes a range that wraps for an empty one.
        let end = iova.checked_add(length as u64).ok_or_else(failed)?;
        let lookup = || Iotlb::lookup(self.iotlb.read().unwrap(), iova, length, access);
        lookup().or_else(|_| {
            // Locked until looked up: an invalidation may forget it again.
            let mut s = self.state.lock().unwrap();
            self.walk(&mut s, &(iova.0..end.0));
            lookup().map_err(|_| failed())
        })
    }
}

/// Guest RAM at `ranges`, all in one memfd, so vfio-user devices can map
/// it for DMA.
pub fn ram(ranges: &[Range<u64>]) -> io::Result<GuestMemoryMmap> {
    // SAFETY: memfd_create takes a NUL-terminated name and returns a new fd
    // or -1.
    let fd = unsafe { libc::memfd_create(c"guest-ram".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd is a new descriptor that nothing else owns.
    let file = Arc::new(unsafe { File::from_raw_fd(fd) });
    let mut offset = 0;
    let mut regions = Vec::new();
    for r in ranges {
        let len = r.end - r.start;
        let at = FileOffset::from_arc(Arc::clone(&file), offset);
        regions.push((GuestAddress(r.start), len as usize, Some(at)));
        offset += len;
    }
    file.set_len(offset)?;
    let ram = GuestMemoryMmap::from_ranges_with_files(&regions).map_err(io::Error::other)?;
    advise_huge_pages(&ram);
    Ok(ram)
}

/// Guest RAM at `ranges` that no other process can map, nor a `Mapper`: the
/// kernel gives it huge pages by default, as it does not to a memfd.
pub fn private_ram(ranges: &[Range<u64>]) -> io::Result<GuestMemoryMmap> {
    let regions: Vec<_> = (ranges.iter())
        .map(|r| (GuestAddress(r.start), (r.end - r.start) as usize))
        .collect();
    let ram = GuestMemoryMmap::from_ranges(&regions).map_err(io::Error::other)?;
    advise_huge_pages(&ram);
    Ok(ram)
}

fn advise_huge_pages(ram: &GuestMemoryMmap) {
    for r in ram.iter() {
        // SAFETY: the advice is for a region's own mapping, and changes none
        // of its contents.
        let failed =
            unsafe { libc::madvise(r.as_ptr().cast(), r.len() as usize, libc::MADV_HUGEPAGE) != 0 };
        if failed {
            debug!("no huge pages: {}", io::Error::last_os_error());
        }
    }
}

#[cfg(test)]
mod tests;
