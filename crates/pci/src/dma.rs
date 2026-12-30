//! What each function reaches by DMA: all of guest RAM, until an IOMMU
//! attaches the function to a domain and it reaches that domain's mappings.
//!
//! A host's device, which does its own DMA, also reaches the BARs of the
//! others that the hierarchy lets it, by the same addresses or mappings.
//!
//! With Address Translation Services, the IOMMU also gives the function
//! those mappings to cache, and it reaches guest RAM by the translated
//! addresses.
//!
//! RAM may have a region whose blocks are plugged in and out as the guest
//! runs. A mapping of it, or the bypass, is then of what is plugged in: as
//! a block comes and goes, so does each function's access to it, with no
//! say of the IOMMU's. A device of the host's has each block mapped apart,
//! to be unmapped alone, and mapped memory is pinned: a block may only be
//! given back to the host once no function has it.

mod in_flight;
mod ram;

pub use in_flight::{InFlight, Readers};
pub use ram::Ram;

use in_flight::AllReaders;
use log::warn;
use ram::Hotplug;
use std::collections::BTreeMap;
use std::fmt;
use std::fs::File;
use std::io;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, RwLockReadGuard};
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
    /// Guest RAM as `requester` reaches it.
    pub fn new(requester: Requester) -> Self {
        let ram = requester.ram.clone();
        let translated = IommuMemory::new(ram.all.clone(), requester, true, ());
        warn_of(ram.attach(translated.iommu()));
        let readers = translated.iommu().readers.add();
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
            translated: self.translated.clone(),
            readers: self.iommu().readers.add(),
        }
    }

    /// The function, as the IOMMU knows it.
    pub fn iommu(&self) -> &Arc<Requester> {
        self.translated.iommu()
    }

    /// Begins I/O that keeps the host's addresses of what it looks up.
    pub fn begin(&self) -> InFlight {
        self.readers.begin()
    }

    /// The memory for as long as `io`, which this began: many accesses then
    /// look up only once whether the function bypasses the IOMMU.
    ///
    /// # Panics
    ///
    /// If another `Memory` began `io`.
    pub fn during<'a>(&'a self, io: &'a InFlight) -> View<'a> {
        assert!(io.is_of(&self.readers), "I/O of another");
        let requester = self.iommu();
        if requester.bypass.load(Ordering::Acquire) && requester.ram.hotplug.is_none() {
            View::Ram(&requester.ram.all)
        } else {
            View::Translated(&self.translated)
        }
    }
}

impl GuestMemory for Memory {
    type PhysicalMemory = GuestMemoryMmap;
    type Bitmap = ();

    fn check_range(&self, addr: GuestAddress, count: usize, access: Permissions) -> bool {
        self.translated.check_range(addr, count, access)
    }

    fn get_slices(
        &self,
        addr: GuestAddress,
        count: usize,
        access: Permissions,
    ) -> GuestMemoryResult<impl GuestMemorySliceIterator<'_, ()>> {
        self.translated.get_slices(addr, count, access)
    }
}

/// What a function's accesses reach while some I/O is in flight. Each case
/// is a type of its own, for its accesses to be compiled apart: those to RAM
/// then cost half as much.
#[derive(Clone, Copy, Debug)]
pub enum View<'a> {
    /// The function bypasses the IOMMU, and all of RAM is there.
    Ram(&'a GuestMemoryMmap),
    /// An IOMMU translates its addresses.
    Translated(&'a IommuMemory<GuestMemoryMmap, Requester>),
}

/// For a device whose DMA the VMM does.
pub fn memory<R: Into<Ram>>(ram: R) -> Memory {
    Memory::new(Requester::new(ram, None).expect("no mapper to fail"))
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
    /// The first device address.
    pub iova: u64,
    /// In bytes.
    pub len: u64,
    /// The guest physical address of `iova`.
    pub gpa: u64,
    /// What the device may do there.
    pub perm: Permissions,
}

impl Mapping {
    /// The part of this in guest physical `range`, which it overlaps.
    fn within(&self, range: &Range<u64>) -> Self {
        let gpa = self.gpa.max(range.start);
        let end = self.gpa.saturating_add(self.len).min(range.end);
        Self {
            iova: self.iova + (gpa - self.gpa),
            len: end - gpa,
            gpa,
            perm: self.perm,
        }
    }
}

/// Memory in a BAR of a host's device, for the DMA of others.
#[derive(Clone, Debug)]
pub struct BarMemory {
    /// The guest physical address it is at.
    pub gpa: u64,
    /// In bytes.
    pub len: u64,
    /// The dma-buf that is this memory.
    pub dma_buf: Arc<File>,
    /// Changes when the mappings made of `dma_buf` before are dead: the kernel
    /// revokes them for good when the device is reset or its memory is off.
    pub epoch: u64,
}

impl PartialEq for BarMemory {
    fn eq(&self, other: &Self) -> bool {
        (self.gpa, self.len, self.epoch) == (other.gpa, other.len, other.epoch)
            && Arc::ptr_eq(&self.dma_buf, &other.dma_buf)
    }
}

impl BarMemory {
    const fn overlaps(&self, start: u64, len: u64) -> bool {
        // To the last byte: the end may be 2^64.
        self.gpa <= start + (len - 1) && start <= self.gpa + (self.len - 1)
    }
}

/// Where a device that does its own DMA, such as a vfio-user server, hears
/// of mappings: as offsets into the file behind guest RAM.
pub trait Mapper: Send + fmt::Debug {
    /// Adds `m`, whose memory is `at`.
    fn map(&mut self, m: &Mapping, at: FileOffset) -> io::Result<()>;
    /// Takes away the mapping of the `len` bytes at `iova`.
    fn unmap(&mut self, iova: u64, len: u64) -> io::Result<()>;
    /// Whether the device can be given memory in others' BARs.
    fn maps_bars(&self) -> bool {
        false
    }
    /// Adds `m`, whose memory is at `offset` in `dma_buf`.
    fn map_bar(&mut self, _m: &Mapping, _dma_buf: &File, _offset: u64) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// An IOMMU's tables, in which it looks up a function's translations as the
/// function needs them, or for a `Mapper`, before.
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
    ram: Ram,
    iotlb: RwLock<Iotlb>,
    state: Mutex<State>,
    /// The mappings are those of `bypass`; changes with `state` locked.
    bypass: AtomicBool,
    device_tlb: Option<Box<dyn DeviceTlb>>,
    maps_bars: bool,
    mappings_max: usize,
    /// Held for a whole change, `state` only while it changes mappings: I/O
    /// the change waits for may need `state` to look up more.
    changing: Mutex<()>,
    readers: AllReaders,
    refused: AtomicU64,
}

#[derive(Debug)]
struct State {
    mappings: BTreeMap<u64, Mapping>,
    mapper: Option<Box<dyn Mapper>>,
    /// What the mapper has mapped, by IOVA.
    mapped: BTreeMap<u64, Mapping>,
    /// Whether the function reaches each block of a hot-plug region.
    plugged: Vec<bool>,
    /// Where to look up what `mappings` lacks, if it is only a cache.
    walker: Option<Box<dyn Walker>>,
    /// What the mapper can map besides RAM; none overlap it or another.
    bars: Vec<BarMemory>,
}

impl Requester {
    /// A function that reaches all of `ram`, which `mapper`, if any, has
    /// mapped, but what is plugged in: that takes `Ram::attach`, as
    /// `Memory::new` does.
    pub fn new<R: Into<Ram>>(ram: R, mapper: Option<Box<dyn Mapper>>) -> io::Result<Self> {
        let ram = ram.into();
        let r = Self {
            mappings_max: mappings_max(&ram.all),
            maps_bars: mapper.as_ref().is_some_and(|m| m.maps_bars()),
            iotlb: RwLock::default(),
            state: Mutex::new(State {
                mappings: BTreeMap::new(),
                mapper,
                mapped: BTreeMap::new(),
                plugged: vec![false; ram.hotplug.as_ref().map_or(0, |h| h.count())],
                walker: None,
                bars: Vec::new(),
            }),
            bypass: AtomicBool::new(true),
            device_tlb: None,
            changing: Mutex::default(),
            readers: AllReaders::default(),
            refused: AtomicU64::new(0),
            ram,
        };
        let mut s = r.state.lock().unwrap();
        for m in r.identity(&s) {
            r.add(&mut s, m)?;
        }
        drop(s);
        Ok(r)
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

    /// Whether the function may ask for each `translation`, and reach guest
    /// RAM by what it gets.
    pub fn ats(&self) -> bool {
        let s = self.state.lock().unwrap();
        s.walker.as_ref().is_some_and(|w| w.ats())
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

    /// Has the function reach what `walker` finds, and nothing it did
    /// before.
    pub fn follow(&self, walker: Box<dyn Walker>) {
        self.change(|s| {
            self.bypass.store(false, Ordering::Release);
            s.walker = Some(walker);
            self.refresh(s, &(0..u64::MAX));
            true
        });
    }

    /// Forgets what the walker found in `range`.
    pub fn invalidate(&self, range: &Range<u64>) {
        self.change(|s| {
            let translates = !self.bypass.load(Ordering::Acquire);
            if translates {
                self.refresh(s, range);
            }
            // Even if it forgot nothing: `walk` may have, and does not wait.
            translates
        });
    }

    /// Whether `reach_bars` has any effect.
    pub const fn maps_bars(&self) -> bool {
        self.maps_bars
    }

    /// Has the function reach `bars`, and no other device's memory: at its
    /// guest physical address if the function bypasses the IOMMU, or else
    /// where the IOMMU maps it. Of any that overlap, RAM and then the first
    /// is reached.
    pub fn reach_bars(&self, bars: Vec<BarMemory>) {
        if !self.maps_bars {
            return;
        }
        let mut now: Vec<BarMemory> = Vec::with_capacity(bars.len());
        for b in bars {
            let ram = |r: &<GuestMemoryMmap as GuestMemoryBackend>::R| {
                b.overlaps(r.start_addr().0, r.len())
            };
            if !self.ram.all.iter().any(ram) && !now.iter().any(|n| b.overlaps(n.gpa, n.len)) {
                now.push(b);
            }
        }
        self.change(|s| {
            if s.bars == now {
                return false;
            }
            let was = std::mem::replace(&mut s.bars, now);
            let changed: Vec<Mapping> = (s.mappings.values())
                .filter(|m| bar(&was, m) != bar(&s.bars, m))
                .copied()
                .collect();
            for m in changed.iter().filter(|m| bar(&was, m).is_some()) {
                warn_of(unmap(s, m));
            }
            for m in &changed {
                if bar(&s.bars, m).is_some() {
                    warn_of(self.tell(s, m));
                }
            }
            if self.bypass.load(Ordering::Acquire) {
                let identity = self.identity(s);
                self.replace(s, &(0..u64::MAX), identity);
            }
            // Only the device reaches them: no I/O of the VMM's is in flight.
            false
        });
    }

    /// Has `f` change the mappings, and if it says it took any away, waits
    /// for the I/O that may have looked them up.
    fn change(&self, f: impl FnOnce(&mut State) -> bool) {
        let changing = self.changing.lock().unwrap();
        let removed = f(&mut self.state.lock().unwrap());
        if removed {
            self.readers.synchronize(&changing);
        }
    }

    /// Forgets what the walker found in `range`, or for a `Mapper`, finds it
    /// again: its device uses mappings without asking.
    fn refresh(&self, s: &mut State, range: &Range<u64>) {
        if s.mapper.is_some() {
            self.walk(s, range);
        } else {
            self.forget(s, range);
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
                let identity = self.identity(s);
                self.replace(s, &(0..u64::MAX), identity);
                self.bypass.store(true, Ordering::Release);
            }
            Translations::Mappings(m) => {
                if s.mapper.is_none() && s.mappings.len() + m.len() > self.mappings_max {
                    self.forget(s, &(0..u64::MAX));
                }
                self.replace(s, range, m);
            }
        }
    }

    fn identity(&self, s: &State) -> Vec<Mapping> {
        let ram = self.ram.all.iter().map(|r| (r.start_addr().0, r.len()));
        let bars = s.bars.iter().map(|b| (b.gpa, b.len));
        ram.chain(bars)
            .map(|(gpa, len)| Mapping {
                iova: gpa,
                len,
                gpa,
                perm: Permissions::ReadWrite,
            })
            .collect()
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
            let identity = self.identity(s);
            let removed = self.replace(s, &(0..u64::MAX), identity);
            self.bypass.store(true, Ordering::Release);
            removed
        });
    }

    /// Replaces every mapping with `mappings`, of which none overlap; those
    /// past `mappings_max` are left out.
    pub fn set<I: IntoIterator<Item = Mapping>>(&self, mappings: I) {
        self.change(|s| {
            self.bypass.store(false, Ordering::Release);
            s.walker = None;
            self.replace(s, &(0..u64::MAX), mappings)
        });
    }

    /// Replaces the mappings that overlap `range` with `mappings`, which
    /// overlap it and not one another; a mapping in both stays as it is.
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
            warn_of(self.add(s, m));
        }
        !stale.is_empty()
    }

    /// Adds a mapping, which overlaps no other; or none of it, if the mapper
    /// fails to.
    pub fn map(&self, m: Mapping) -> io::Result<()> {
        let mut result = Ok(());
        self.change(|s| {
            self.bypass.store(false, Ordering::Release);
            result = self.add(s, m);
            if result.is_err() {
                s.mappings.remove(&m.iova);
                self.remove(s, &m);
            }
            result.is_err()
        });
        result
    }

    /// Removes the mapping that starts at `iova`, if there is one. If the
    /// mapper fails to, the mapping stays, as the device may still reach
    /// what it maps.
    pub fn unmap(&self, iova: u64) -> io::Result<()> {
        let mut result = Ok(());
        self.change(|s| {
            self.bypass.store(false, Ordering::Release);
            let Some(m) = s.mappings.get(&iova).copied() else {
                return false;
            };
            result = parts(s, &m).iter().try_for_each(|m| unmap(s, m));
            if result.is_err() {
                return false;
            }
            s.mappings.remove(&iova);
            self.remove(s, &m);
            true
        });
        result
    }

    /// Has the function reach `blocks`, where it does not yet, or if the
    /// mapper fails to map one, only some.
    fn plug(&self, h: &Hotplug, blocks: &Range<usize>) -> io::Result<()> {
        let mut s = self.state.lock().unwrap();
        s.plugged[blocks.clone()].fill(true);
        let parts: Vec<_> = (s.mappings.values())
            .flat_map(|m| h.parts(*m, blocks.clone()))
            .collect();
        parts.iter().try_for_each(|(_, m)| self.reach(&mut s, m))
    }

    /// Has the function reach none of `blocks`, and waits for its I/O there;
    /// or if the mapper fails to unmap one, it may reach any of them.
    fn unplug(&self, h: &Hotplug, blocks: &Range<usize>) -> io::Result<()> {
        let mut result = Ok(());
        self.change(|s| {
            // Not by `mappings`: those have gone that the mapper failed to
            // unmap.
            let mapped: Vec<_> = (s.mapped.values())
                .filter(|m| h.parts(**m, blocks.clone()).next().is_some())
                .copied()
                .collect();
            result = mapped.iter().try_for_each(|m| unmap(s, m));
            if result.is_err() {
                return false;
            }
            s.plugged[blocks.clone()].fill(false);
            let mut iotlb = self.iotlb.write().unwrap();
            for m in s.mappings.values() {
                for (_, m) in h.parts(*m, blocks.clone()) {
                    iotlb.invalidate_mapping(GuestAddress(m.iova), m.len as usize);
                }
            }
            true
        });
        result
    }

    /// What of `m` is there to be reached: all but the blocks that are not
    /// plugged in.
    fn present(&self, s: &State, m: &Mapping) -> Vec<Mapping> {
        let end = m.gpa.saturating_add(m.len);
        match &self.ram.hotplug {
            Some(h) if !h.blocks(&(m.gpa..end)).is_empty() => {
                let blocks = h.parts(*m, 0..h.count()).filter(|(n, _)| s.plugged[*n]);
                h.below(m)
                    .into_iter()
                    .chain(blocks.map(|(_, m)| m))
                    .collect()
            }
            _ => vec![*m],
        }
    }

    /// Adds `m`, even if the mapper fails to.
    fn add(&self, s: &mut State, m: Mapping) -> io::Result<()> {
        s.mappings.insert(m.iova, m);
        let mut result = Ok(());
        for m in self.present(s, &m) {
            let reached = self.reach(s, &m);
            result = result.and(reached);
        }
        result
    }

    /// Has the function reach `m`, a part of a mapping.
    fn reach(&self, s: &mut State, m: &Mapping) -> io::Result<()> {
        let mut iotlb = self.iotlb.write().unwrap();
        // Only the length overflows, and IOVAs end within 64 bits.
        drop(iotlb.set_mapping(
            GuestAddress(m.iova),
            GuestAddress(m.gpa),
            m.len as usize,
            m.perm,
        ));
        drop(iotlb);
        self.tell(s, m)
    }

    /// Has the mapper, if there is one, add `m`, unless it has.
    fn tell(&self, s: &mut State, m: &Mapping) -> io::Result<()> {
        let Some(mapper) = &mut s.mapper else {
            return Ok(());
        };
        if m.perm == Permissions::No || s.mapped.get(&m.iova) == Some(m) {
            return Ok(());
        }
        let told = if let Some(at) = self.backing(m) {
            mapper.map(m, at)
        } else if let Some(b) = bar(&s.bars, m) {
            mapper.map_bar(m, &b.dma_buf, m.gpa - b.gpa)
        } else {
            // It reaches nothing there, unless a BAR comes to be.
            warn!("DMA map {m:x?}: neither guest RAM nor a BAR it reaches");
            return Ok(());
        };
        told.map_err(|e| io::Error::new(e.kind(), format!("DMA map {m:x?}: {e}")))?;
        s.mapped.insert(m.iova, *m);
        Ok(())
    }

    fn remove(&self, s: &mut State, m: &Mapping) {
        let range = GuestAddress(m.iova);
        self.iotlb
            .write()
            .unwrap()
            .invalidate_mapping(range, m.len as usize);
        for m in &parts(s, m) {
            warn_of(unmap(s, m));
        }
    }

    /// What is behind the guest RAM `m` maps, if it is RAM.
    fn backing(&self, m: &Mapping) -> Option<FileOffset> {
        let r = self.ram.all.find_region(GuestAddress(m.gpa))?;
        let at = m.gpa - r.start_addr().0;
        let f = r.file_offset()?;
        (at + m.len <= r.len()).then(|| FileOffset::from_arc(Arc::clone(f.arc()), f.start() + at))
    }
}

/// The one of `bars` that all of `m` is in.
fn bar<'a>(bars: &'a [BarMemory], m: &Mapping) -> Option<&'a BarMemory> {
    bars.iter().find(|b| {
        let at = m.gpa.checked_sub(b.gpa);
        at.is_some_and(|at| at < b.len && m.len <= b.len - at)
    })
}

/// What the mapper has mapped of `m`, which may be in parts.
fn parts(s: &State, m: &Mapping) -> Vec<Mapping> {
    let parts = s.mapped.range(m.iova..=m.iova + (m.len - 1));
    parts.map(|(_, m)| *m).collect()
}

/// Has the mapper, if it mapped `m`, take it away.
fn unmap(s: &mut State, m: &Mapping) -> io::Result<()> {
    if let Some(mapper) = &mut s.mapper
        && s.mapped.get(&m.iova) == Some(m)
    {
        (mapper.unmap(m.iova, m.len))
            .map_err(|e| io::Error::new(e.kind(), format!("DMA unmap {m:x?}: {e}")))?;
        s.mapped.remove(&m.iova);
    }
    Ok(())
}

fn warn_of(result: io::Result<()>) {
    if let Err(e) = result {
        warn!("{e}");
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

#[cfg(test)]
mod tests;
