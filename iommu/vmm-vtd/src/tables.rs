//! The root, context and second-level page tables in guest memory.

use log::warn;
use std::ops::Range;
use vm_memory::{
    Bytes, GuestAddress, GuestMemoryBackend, GuestMemoryMmap, GuestMemoryRegion, Permissions,
};
use vmm_pci::dma::{Mapping, Translations, Walker, mappings_max};

const PRESENT: u64 = 1;
const ADDR: u64 = 0x000f_ffff_ffff_f000;
const READ: u64 = 1;
const WRITE: u64 = 1 << 1;
/// A second-level entry above the last level that maps a page.
const PAGE_SIZE: u64 = 1 << 7;
const UNTRANSLATED: u64 = 0;
const DEVICE_TLB: u64 = 1;
const PASS_THROUGH: u64 = 2;

/// How the unit translates a function's requests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Context {
    /// Translation is off: requests reach guest RAM at their own addresses.
    Off,
    /// The function has no context entry; nothing reaches memory.
    Blocked,
    /// As if translation were off, in `domain`.
    PassThrough { domain: u16 },
    /// Through the second-level tables at `table`, of `levels` levels; with
    /// `device_tlb`, the function may also cache their translations.
    Translated {
        domain: u16,
        table: u64,
        levels: u32,
        device_tlb: bool,
    },
}

impl Context {
    /// The domain whose invalidations reach the function: caching mode
    /// keeps entries that are not present in domain 0.
    pub(crate) const fn domain(self) -> Option<u16> {
        match self {
            Self::Off => None,
            Self::Blocked => Some(0),
            Self::PassThrough { domain } | Self::Translated { domain, .. } => Some(domain),
        }
    }
}

fn read(ram: &GuestMemoryMmap, at: u64) -> Option<u64> {
    ram.read_obj(GuestAddress(at)).ok()
}

/// The context of Requester ID `sid` in the root table at `root`.
pub(crate) fn context(ram: &GuestMemoryMmap, root: u64, sid: u16) -> Context {
    let [bus, devfn] = sid.to_be_bytes();
    let entry = |table: u64, n: u8| {
        let at = table + u64::from(n) * 16;
        Some((read(ram, at)?, read(ram, at + 8)?))
    };
    let Some((root_entry, _)) = entry(root, bus).filter(|(lo, _)| lo & PRESENT != 0) else {
        return Context::Blocked;
    };
    let Some((lo, hi)) = entry(root_entry & ADDR, devfn).filter(|(lo, _)| lo & PRESENT != 0) else {
        return Context::Blocked;
    };
    let domain = (hi >> 8) as u16;
    let translation = (lo >> 2) & 3;
    match (translation, hi & 7) {
        (UNTRANSLATED | DEVICE_TLB, width @ (1 | 2)) => Context::Translated {
            domain,
            table: lo & ADDR,
            levels: 2 + width as u32,
            device_tlb: translation == DEVICE_TLB,
        },
        (PASS_THROUGH, _) => Context::PassThrough { domain },
        _ => Context::Blocked,
    }
}

/// The tables as Requester ID `sid` reaches them from the root table at
/// `root`.
#[derive(Debug)]
pub(crate) struct Tables {
    pub(crate) ram: GuestMemoryMmap,
    pub(crate) root: u64,
    pub(crate) sid: u16,
}

impl Walker for Tables {
    fn walk(&self, range: &Range<u64>) -> Translations {
        match context(&self.ram, self.root, self.sid) {
            Context::Off | Context::PassThrough { .. } => Translations::Bypass,
            Context::Blocked => Translations::Mappings(Vec::new()),
            Context::Translated { table, levels, .. } => {
                Translations::Mappings(mappings(&self.ram, table, levels, range))
            }
        }
    }

    fn ats(&self) -> bool {
        matches!(
            context(&self.ram, self.root, self.sid),
            Context::Translated {
                device_tlb: true,
                ..
            }
        )
    }
}

/// What the tables at `table`, of `levels` levels, map in `range`: a
/// mapping for each page that overlaps it, with the permissions of every
/// entry on the way, in IOVA order.
///
/// Tables may point to one another in a loop, so the walk ends at
/// `mappings_max` mappings, or once it has read more tables than RAM has
/// pages to hold.
pub(crate) fn mappings(
    ram: &GuestMemoryMmap,
    table: u64,
    levels: u32,
    range: &Range<u64>,
) -> Vec<Mapping> {
    let mut walk = Walk {
        ram,
        range,
        tables_left: ram.iter().map(|r| r.len() / 4096).sum(),
        mappings_max: mappings_max(ram),
        out: Vec::new(),
    };
    if walk
        .table(table, levels, 0, Permissions::ReadWrite)
        .is_none()
    {
        warn!("VT-d: the tables at {table:#x} map too much");
    }
    walk.out
}

struct Walk<'a> {
    ram: &'a GuestMemoryMmap,
    range: &'a Range<u64>,
    tables_left: u64,
    mappings_max: usize,
    out: Vec<Mapping>,
}

impl Walk<'_> {
    /// Adds what the table at `table` maps from `base` on; None once the
    /// walk is at a limit.
    fn table(&mut self, table: u64, level: u32, base: u64, perm: Permissions) -> Option<()> {
        let range = self.range;
        let shift = 12 + 9 * (level - 1);
        let end = base + (512 << shift);
        if range.end <= base || range.start >= end {
            return Some(());
        }
        self.tables_left = self.tables_left.checked_sub(1)?;
        let first = (range.start.max(base) - base) >> shift;
        let last = (range.end.min(end) - 1 - base) >> shift;
        for i in first..=last {
            let Some(e) = read(self.ram, table + i * 8) else {
                continue;
            };
            let perm = perm
                & match e & (READ | WRITE) {
                    0 => continue,
                    READ => Permissions::Read,
                    WRITE => Permissions::Write,
                    _ => Permissions::ReadWrite,
                };
            let iova = base + (i << shift);
            match (level, e & PAGE_SIZE != 0) {
                (1, _) | (2 | 3, true) => {
                    if self.out.len() == self.mappings_max {
                        return None;
                    }
                    let len = 1 << shift;
                    let gpa = e & ADDR & !(len - 1);
                    self.out.push(Mapping {
                        iova,
                        len,
                        gpa,
                        perm,
                    });
                }
                (_, true) => {}
                (_, false) => self.table(e & ADDR, level - 1, iova, perm)?,
            }
        }
        Some(())
    }
}
