use super::{Mapping, Requester};
use std::io;
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use vm_memory::{GuestMemoryBackend, GuestMemoryMmap, GuestMemoryRegion};

/// Guest RAM, for the functions that are to reach it: some of it may be a
/// hot-plug region, of which they reach only the blocks plugged in.
#[derive(Clone, Debug)]
pub struct Ram {
    /// With all of the region.
    pub(super) all: GuestMemoryMmap,
    pub(super) hotplug: Option<Arc<Hotplug>>,
}

#[derive(Debug)]
pub(super) struct Hotplug {
    region: Range<u64>,
    block_size: u64,
    state: Mutex<State>,
    /// In bytes, to be read while `state` is locked.
    plugged: AtomicU64,
}

#[derive(Debug)]
struct State {
    /// Whether each block is plugged in.
    plugged: Vec<bool>,
    requesters: Vec<Weak<Requester>>,
}

impl From<GuestMemoryMmap> for Ram {
    /// Without a hot-plug region.
    fn from(all: GuestMemoryMmap) -> Self {
        Self { all, hotplug: None }
    }
}

impl From<&GuestMemoryMmap> for Ram {
    fn from(all: &GuestMemoryMmap) -> Self {
        all.clone().into()
    }
}

impl From<&Self> for Ram {
    fn from(ram: &Self) -> Self {
        ram.clone()
    }
}

impl Ram {
    /// Of `all`, the memory of `region` is only there in the blocks of
    /// `block_size` bytes that are plugged in, which at first are none.
    ///
    /// # Panics
    ///
    /// If `region` is not of whole blocks.
    pub fn with_hotplug(all: GuestMemoryMmap, region: Range<u64>, block_size: u64) -> Self {
        let len = region.end - region.start;
        assert!(len.is_multiple_of(block_size), "blocks of {block_size:#x}");
        let state = State {
            plugged: vec![false; (len / block_size) as usize],
            requesters: Vec::new(),
        };
        let hotplug = Hotplug {
            region,
            block_size,
            state: Mutex::new(state),
            plugged: AtomicU64::new(0),
        };
        Self {
            all,
            hotplug: Some(Arc::new(hotplug)),
        }
    }

    /// All of it, with what is not plugged in.
    pub const fn all(&self) -> &GuestMemoryMmap {
        &self.all
    }

    /// Whether a device that maps memory for itself may map this.
    pub fn is_shared(&self) -> bool {
        self.all.iter().all(|r| r.file_offset().is_some())
    }

    /// Has `requester`, until it drops, reach the blocks that are plugged in.
    pub fn attach(&self, requester: &Arc<Requester>) -> io::Result<()> {
        let Some(h) = &self.hotplug else {
            return Ok(());
        };
        let mut state = h.state.lock().unwrap();
        for (n, _) in state.plugged.iter().enumerate().filter(|(_, p)| **p) {
            requester.plug(h, &(n..n + 1))?;
        }
        state.requesters.retain(|r| r.strong_count() > 0);
        state.requesters.push(Arc::downgrade(requester));
        Ok(())
    }

    /// How many bytes of the hot-plug region are plugged in.
    pub fn plugged(&self) -> u64 {
        (self.hotplug.as_ref()).map_or(0, |h| h.plugged.load(Ordering::Acquire))
    }

    /// Where memory is plugged in.
    pub fn plugged_ranges(&self) -> Vec<Range<u64>> {
        let mut ranges: Vec<Range<u64>> = Vec::new();
        if let Some(h) = &self.hotplug {
            let state = h.state.lock().unwrap();
            for (n, _) in (0_u64..).zip(&state.plugged).filter(|(_, p)| **p) {
                let start = h.region.start + n * h.block_size;
                let end = start + h.block_size;
                match ranges.last_mut() {
                    Some(last) if last.end == start => last.end = end,
                    _ => ranges.push(start..end),
                }
            }
        }
        ranges
    }

    /// How many bytes of `range`, which is of whole blocks of the hot-plug
    /// region, are plugged in.
    pub fn plugged_in(&self, range: &Range<u64>) -> u64 {
        self.hotplug.as_ref().map_or(0, |h| {
            let plugged = &h.state.lock().unwrap().plugged[h.blocks(range)];
            plugged.iter().filter(|p| **p).count() as u64 * h.block_size
        })
    }

    /// Has every function reach `range`, whole blocks of which none is
    /// plugged in, or if one cannot, none.
    pub fn plug(&self, range: &Range<u64>) -> io::Result<()> {
        self.change(range, true)
    }

    /// Has no function reach `range`, whole blocks which are all plugged in,
    /// wherever an IOMMU maps it. Once this returns, no I/O to it is in flight, and no
    /// device has it mapped; or if one still does, this fails, and all is as
    /// before.
    pub fn unplug(&self, range: &Range<u64>) -> io::Result<()> {
        self.change(range, false)
    }

    fn change(&self, range: &Range<u64>, plug: bool) -> io::Result<()> {
        let h = self.hotplug.as_ref().ok_or(io::ErrorKind::Unsupported)?;
        let blocks = h.blocks(range);
        let mut state = h.state.lock().unwrap();
        if state.plugged[blocks.clone()].contains(&plug) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let requesters: Vec<_> = state.requesters.iter().filter_map(Weak::upgrade).collect();
        let change = |r: &Arc<Requester>, plug| {
            if plug {
                r.plug(h, &blocks)
            } else {
                r.unplug(h, &blocks)
            }
        };
        if let Err(e) = requesters.iter().try_for_each(|r| change(r, plug)) {
            for r in &requesters {
                super::warn_of(change(r, !plug));
            }
            return Err(e);
        }
        state.plugged[blocks].fill(plug);
        let plugged = state.plugged.iter().filter(|p| **p).count() as u64;
        h.plugged.store(plugged * h.block_size, Ordering::Release);
        Ok(())
    }
}

impl Hotplug {
    pub(super) const fn count(&self) -> usize {
        ((self.region.end - self.region.start) / self.block_size) as usize
    }

    /// The blocks that any of `range` is in.
    pub(super) fn blocks(&self, range: &Range<u64>) -> Range<usize> {
        let start = range.start.max(self.region.start);
        let end = range.end.min(self.region.end);
        if start >= end {
            return 0..0;
        }
        let block = |at: u64| ((at - self.region.start) / self.block_size) as usize;
        block(start)..block(end - 1) + 1
    }

    /// The part of `m` in each of the blocks `of`, with the block's number.
    pub(super) fn parts(
        &self,
        m: Mapping,
        of: Range<usize>,
    ) -> impl Iterator<Item = (usize, Mapping)> {
        let end = m.gpa.saturating_add(m.len);
        let blocks = self.blocks(&(m.gpa..end));
        let (region, size) = (self.region.start, self.block_size);
        (blocks.start.max(of.start)..blocks.end.min(of.end)).map(move |n| {
            let block = region + n as u64 * size;
            (n, m.within(&(block..block + size)))
        })
    }

    /// What is below the region of a mapping that is partly in it.
    pub(super) fn below(&self, m: &Mapping) -> Option<Mapping> {
        (m.gpa < self.region.start).then(|| m.within(&(0..self.region.start)))
    }
}
