//! The root, context and second-level page tables in guest memory.

use std::collections::BTreeMap;
use std::ops::Range;
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap, Permissions};

const PRESENT: u64 = 1;
const ADDR: u64 = 0x000f_ffff_ffff_f000;
const READ: u64 = 1;
const WRITE: u64 = 1 << 1;
/// A second-level entry above the last level that maps a page.
const PAGE_SIZE: u64 = 1 << 7;
const UNTRANSLATED: u64 = 0;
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
    /// Through the second-level tables at `table`, of `levels` levels.
    Translated { domain: u16, table: u64, levels: u32 },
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

/// A leaf of the second-level tables.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Page {
    pub gpa: u64,
    pub len: u64,
    pub perm: Permissions,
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
    let Some((lo, hi)) = entry(root_entry & ADDR, devfn).filter(|(lo, _)| lo & PRESENT != 0)
    else {
        return Context::Blocked;
    };
    let domain = (hi >> 8) as u16;
    match ((lo >> 2) & 3, hi & 7) {
        (UNTRANSLATED, 1) => Context::Translated {
            domain,
            table: lo & ADDR,
            levels: 3,
        },
        (UNTRANSLATED, 2) => Context::Translated {
            domain,
            table: lo & ADDR,
            levels: 4,
        },
        (PASS_THROUGH, _) => Context::PassThrough { domain },
        _ => Context::Blocked,
    }
}

/// The span of the tables of `levels` levels.
pub(crate) const fn span(levels: u32) -> u64 {
    1 << (12 + 9 * levels)
}

/// The leaves of the tables at `table`, of `levels` levels, that map any
/// of `range`, by IOVA, each with the permissions of every entry above it.
pub(crate) fn pages(
    ram: &GuestMemoryMmap,
    table: u64,
    levels: u32,
    range: &Range<u64>,
) -> BTreeMap<u64, Page> {
    let mut out = BTreeMap::new();
    walk(ram, table, levels, 0, range, Permissions::ReadWrite, &mut out);
    out
}

fn walk(
    ram: &GuestMemoryMmap,
    table: u64,
    level: u32,
    base: u64,
    range: &Range<u64>,
    perm: Permissions,
    out: &mut BTreeMap<u64, Page>,
) {
    let shift = 12 + 9 * (level - 1);
    let end = base + span(level);
    if range.end <= base || range.start >= end {
        return;
    }
    let first = (range.start.max(base) - base) >> shift;
    let last = (range.end.min(end) - 1 - base) >> shift;
    for i in first..=last {
        let Some(e) = read(ram, table + i * 8) else {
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
                let len = 1 << shift;
                let gpa = e & ADDR & !(len - 1);
                out.insert(iova, Page { gpa, len, perm });
            }
            (_, true) => {}
            (_, false) => walk(ram, e & ADDR, level - 1, iova, range, perm, out),
        }
    }
}
