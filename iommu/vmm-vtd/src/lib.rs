//! An Intel VT-d DMA remapping hardware unit: legacy root and context
//! tables, second-level page tables of 3 or 4 levels, pass-through, and
//! queued invalidation. It has Caching Mode, so the driver invalidates
//! every entry it changes, present or not, and each function's mappings
//! follow its tables as the driver invalidates them. It has no interrupt
//! remapping, fault recording, scalable mode or Device-TLBs.

mod tables;

use log::warn;
use pci_irq::Irq;
use pci_spec::Bdf;
use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::ops::Range;
use std::sync::{Arc, Mutex};
use tables::{Context, Page};
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};
use vmm_pci::dma::{Mapping, Requester};

/// The size of the registers.
pub const SIZE: u64 = 0x1000;

const VER: u64 = 0x00;
const CAP: u64 = 0x08;
const ECAP: u64 = 0x10;
/// GCMD, and GSTS above it.
const GCMD: u64 = 0x18;
const RTADDR: u64 = 0x20;
const CCMD: u64 = 0x28;
/// FSTS is the upper half.
const FSTS: u64 = 0x30;
/// FECTL, and FEDATA above it.
const FECTL: u64 = 0x38;
/// FEADDR, and FEUADDR above it.
const FEADDR: u64 = 0x40;
const IQH: u64 = 0x80;
const IQT: u64 = 0x88;
const IQA: u64 = 0x90;
/// ICS is the upper half.
const ICS: u64 = 0x98;
/// IECTL, and IEDATA above it.
const IECTL: u64 = 0xa0;
/// IEADDR, and IEUADDR above it.
const IEADDR: u64 = 0xa8;
const IVA: u64 = 0x200;
const IOTLB: u64 = 0x208;
/// The fault recording register, which never records one.
const FRCD: u64 = 0x220;

const VERSION: u64 = 0x10;
/// The largest page-selective invalidation, 2^MAMV pages.
const MAMV: u64 = 18;
/// 16-bit domain IDs, Caching Mode, 3- and 4-level tables, 48-bit
/// addresses, 2 MiB and 1 GiB pages, page-selective invalidation, one
/// fault recording register, and read and write draining.
const CAPABILITY: u64 = 6
    | 1 << 7
    | 0b0110 << 8
    | 47 << 16
    | (FRCD / 16) << 24
    | 0b11 << 34
    | 1 << 39
    | MAMV << 48
    | 1 << 54
    | 1 << 55;
/// Coherent page walks, queued invalidation and pass-through.
const EXTENDED_CAPABILITY: u64 = 1 | 1 << 1 | 1 << 6 | (IVA / 16) << 8;

/// GCMD bits, and the GSTS bits that report them.
const TE: u32 = 1 << 31;
const SRTP: u32 = 1 << 30;
const QIE: u32 = 1 << 26;
const SIRTP: u32 = 1 << 24;
const CFI: u32 = 1 << 23;

/// FSTS: Invalidation Queue Error, and the bits a write clears.
const IQE: u32 = 1 << 4;
const FSTS_W1C: u32 = 0x71;
/// ICS: Invalidation Wait Descriptor Complete.
const IWC: u32 = 1;
/// The legacy queue's tail, a 128-bit descriptor index.
const QUEUE_TAIL: u64 = 0x7fff0;
/// CCMD and IOTLB: invalidate, and the granularity asked and done.
const ICC: u64 = 1 << 63;
const IVT: u64 = 1 << 63;

/// An event interrupt: the control register's Interrupt Mask and
/// Interrupt Pending, and the message.
#[derive(Debug)]
struct Event {
    control: u32,
    data: u32,
    addr: u64,
}

const IM: u32 = 1 << 31;
const IP: u32 = 1 << 30;

impl Default for Event {
    fn default() -> Self {
        Self {
            control: IM,
            data: 0,
            addr: 0,
        }
    }
}

impl Event {
    fn raise(&mut self, irq: &Irq) {
        if self.control & IM == 0 {
            irq.msi(self.addr, self.data);
        } else {
            self.control |= IP;
        }
    }

    fn set_control(&mut self, value: u32, irq: &Irq) {
        self.control = self.control & IP | value & IM;
        if self.control == IP {
            self.control = 0;
            irq.msi(self.addr, self.data);
        }
    }
}

/// What an invalidation reaches.
#[derive(Clone, Copy, Debug)]
enum Scope {
    All,
    Domain(u16),
    /// The functions whose Requester IDs match `sid` outside `mask`.
    Functions {
        sid: u16,
        mask: u16,
    },
    /// The IOVAs `range` in a domain.
    Pages {
        domain: u16,
        range: (u64, u64),
    },
}

/// A function the unit translates.
#[derive(Debug)]
struct Function {
    requester: Arc<Requester>,
    /// The context last read, none before the first.
    context: Option<Context>,
    /// What `requester` maps, by IOVA, while translated.
    pages: BTreeMap<u64, Page>,
}

/// A DMA remapping hardware unit; the registers are `SIZE` bytes.
#[derive(Debug)]
pub struct RemappingUnit(Mutex<State>);

#[derive(Debug)]
struct State {
    ram: GuestMemoryMmap,
    irq: Irq,
    status: u32,
    root_table: u64,
    /// The root table the driver last set.
    root: u64,
    context_command: u64,
    invalidate_address: u64,
    iotlb_command: u64,
    fault_status: u32,
    fault_event: Event,
    queue_head: u64,
    queue_tail: u64,
    queue_address: u64,
    completion_status: u32,
    completion_event: Event,
    functions: BTreeMap<u16, Function>,
}

impl RemappingUnit {
    /// With translation off; its tables are in `ram`, and its events go to
    /// `irq`.
    pub fn new(ram: GuestMemoryMmap, irq: Irq) -> Self {
        Self(Mutex::new(State {
            ram,
            irq,
            status: 0,
            root_table: 0,
            root: 0,
            context_command: 0,
            invalidate_address: 0,
            iotlb_command: 0,
            fault_status: 0,
            fault_event: Event::default(),
            queue_head: 0,
            queue_tail: 0,
            queue_address: 0,
            completion_status: 0,
            completion_event: Event::default(),
            functions: BTreeMap::new(),
        }))
    }

    /// Makes the functions it translates `now`. A function that comes to a
    /// Requester ID takes that ID's context.
    pub fn sync(&self, now: Vec<(Bdf, Arc<Requester>)>) {
        let mut s = self.0.lock().unwrap();
        let now: BTreeMap<u16, Arc<Requester>> =
            now.into_iter().map(|(at, r)| (at.id(), r)).collect();
        s.functions
            .retain(|sid, f| now.get(sid).is_some_and(|r| Arc::ptr_eq(r, &f.requester)));
        for (sid, requester) in now {
            if let Entry::Vacant(e) = s.functions.entry(sid) {
                e.insert(Function {
                    requester,
                    context: None,
                    pages: BTreeMap::new(),
                });
                s.reload(sid);
            }
        }
    }

    /// Reads `data.len()` bytes of the registers at `offset`.
    pub fn read(&self, offset: u64, data: &mut [u8]) {
        let s = self.0.lock().unwrap();
        let at = offset & !7;
        let value = s.register(at).to_le_bytes();
        let from = (offset - at) as usize;
        match value.get(from..from + data.len()) {
            Some(bytes) => data.copy_from_slice(bytes),
            None => data.fill(0),
        }
    }

    /// Writes `data` to the registers at `offset`.
    pub fn write(&self, offset: u64, data: &[u8]) {
        let at = offset & !7;
        let from = (offset - at) as usize;
        let mut value = [0; 8];
        let mut written = [0; 8];
        let Some(bytes) = value.get_mut(from..from + data.len()) else {
            return;
        };
        bytes.copy_from_slice(data);
        written[from..from + data.len()].fill(0xff);
        let mut s = self.0.lock().unwrap();
        s.write(at, u64::from_le_bytes(value), u64::from_le_bytes(written));
    }
}

impl State {
    /// The 8 bytes of registers at `at`.
    fn register(&self, at: u64) -> u64 {
        let pair = |lo: u32, hi: u32| u64::from(hi) << 32 | u64::from(lo);
        match at {
            VER => VERSION,
            CAP => CAPABILITY,
            ECAP => EXTENDED_CAPABILITY,
            GCMD => pair(0, self.status),
            RTADDR => self.root_table,
            CCMD => self.context_command,
            FSTS => pair(0, self.fault_status),
            FECTL => pair(self.fault_event.control, self.fault_event.data),
            FEADDR => self.fault_event.addr,
            IQH => self.queue_head,
            IQT => self.queue_tail,
            IQA => self.queue_address,
            ICS => pair(0, self.completion_status),
            IECTL => pair(self.completion_event.control, self.completion_event.data),
            IEADDR => self.completion_event.addr,
            IVA => self.invalidate_address,
            IOTLB => self.iotlb_command,
            _ => 0,
        }
    }

    /// Writes the bytes of `value` that `written` selects to the 8 bytes
    /// of registers at `at`.
    fn write(&mut self, at: u64, value: u64, written: u64) {
        let merge = |old: u64| old & !written | value & written;
        let (low, high) = (written as u32 != 0, written >> 32 != 0);
        let (lo, hi) = (value as u32, (value >> 32) as u32);
        match at {
            GCMD if low => self.command(lo),
            RTADDR => self.root_table = merge(self.root_table),
            CCMD => {
                let command = merge(self.context_command);
                self.context_command = command;
                if command & ICC != 0 {
                    self.invalidate_contexts(command);
                }
            }
            FSTS if high => {
                self.fault_status &= !(hi & FSTS_W1C);
                self.run_queue();
            }
            FECTL => {
                if low {
                    self.fault_event.set_control(lo, &self.irq);
                }
                if high {
                    self.fault_event.data = hi;
                }
            }
            FEADDR => self.fault_event.addr = merge(self.fault_event.addr),
            IQT => {
                self.queue_tail = merge(self.queue_tail) & QUEUE_TAIL;
                self.run_queue();
            }
            IQA => self.queue_address = merge(self.queue_address),
            ICS if high => self.completion_status &= !(hi & IWC),
            IECTL => {
                if low {
                    self.completion_event.set_control(lo, &self.irq);
                }
                if high {
                    self.completion_event.data = hi;
                }
            }
            IEADDR => self.completion_event.addr = merge(self.completion_event.addr),
            IVA => self.invalidate_address = merge(self.invalidate_address),
            IOTLB => {
                let command = merge(self.iotlb_command);
                self.iotlb_command = command;
                if command & IVT != 0 {
                    self.invalidate_iotlb(command);
                }
            }
            _ => {}
        }
    }

    /// A write to GCMD.
    fn command(&mut self, command: u32) {
        let was = self.status;
        if command & SRTP != 0 {
            if self.root_table & 0xc00 != 0 {
                warn!("VT-d: only legacy root tables are supported");
            }
            self.root = self.root_table & !0xfff;
            self.status |= SRTP;
        }
        if command & SIRTP != 0 {
            self.status |= SIRTP;
        }
        if command & QIE != 0 && was & QIE == 0 {
            self.queue_head = 0;
        }
        self.status = self.status & !(TE | QIE | CFI) | command & (TE | QIE | CFI);
        if (was ^ self.status) & TE != 0 {
            self.invalidate(Scope::All, true);
        }
    }

    /// The context of `sid` as the tables now have it.
    fn context(&self, sid: u16) -> Context {
        if self.status & TE == 0 {
            Context::Off
        } else if self.status & SRTP == 0 {
            Context::Blocked
        } else {
            tables::context(&self.ram, self.root, sid)
        }
    }

    /// Reads the context of `sid` again, and its tables if it has any.
    fn reload(&mut self, sid: u16) {
        let context = self.context(sid);
        let Some(f) = self.functions.get_mut(&sid) else {
            return;
        };
        if f.context == Some(context) {
            if let Context::Translated { table, levels, .. } = context {
                update(&self.ram, f, table, levels, &(0..tables::span(levels)));
            }
            return;
        }
        f.context = Some(context);
        f.pages.clear();
        match context {
            Context::Off | Context::PassThrough { .. } => f.requester.bypass(),
            Context::Blocked => f.requester.set([]),
            Context::Translated { table, levels, .. } => {
                f.pages = tables::pages(&self.ram, table, levels, &(0..tables::span(levels)));
                f.requester.set(f.pages.iter().map(|(&iova, p)| mapping(iova, p)));
            }
        }
    }

    /// Has the functions `scope` reaches follow their tables again: their
    /// contexts too, if `contexts`.
    fn invalidate(&mut self, scope: Scope, contexts: bool) {
        let sids: Vec<u16> = self.functions.keys().copied().collect();
        for sid in sids {
            let cached = self.functions[&sid].context;
            let reached = match scope {
                Scope::All => true,
                Scope::Domain(d) | Scope::Pages { domain: d, .. } => {
                    cached.and_then(Context::domain) == Some(d)
                        || (contexts && self.context(sid).domain() == Some(d))
                }
                Scope::Functions { sid: s, mask } => sid & !mask == s & !mask,
            };
            if !reached {
                continue;
            }
            if contexts {
                self.reload(sid);
            } else if let Some(Context::Translated { table, levels, .. }) = cached {
                let range = match scope {
                    Scope::Pages { range, .. } => range.0..range.1,
                    Scope::All | Scope::Domain(_) | Scope::Functions { .. } => {
                        0..tables::span(levels)
                    }
                };
                let f = self.functions.get_mut(&sid).expect("listed");
                update(&self.ram, f, table, levels, &range);
            }
        }
    }

    /// A context-cache invalidation by CCMD.
    fn invalidate_contexts(&mut self, command: u64) {
        let granularity = (command >> 61) & 3;
        let scope = match granularity {
            2 => Scope::Domain(command as u16),
            3 => function_scope(command >> 16),
            _ => Scope::All,
        };
        self.invalidate(scope, true);
        self.context_command = command & !(ICC | 3 << 59) | granularity.max(1) << 59;
    }

    /// An IOTLB invalidation by the IOTLB register.
    fn invalidate_iotlb(&mut self, command: u64) {
        let granularity = (command >> 60) & 3;
        let domain = (command >> 32) as u16;
        let scope = match granularity {
            2 => Scope::Domain(domain),
            3 => page_scope(domain, self.invalidate_address),
            _ => Scope::All,
        };
        self.invalidate(scope, false);
        self.iotlb_command = command & !(IVT | 3 << 57) | granularity.max(1) << 57;
    }

    /// Carries out the descriptors from the head of the invalidation queue
    /// to its tail.
    fn run_queue(&mut self) {
        if self.status & QIE == 0 || self.fault_status & IQE != 0 {
            return;
        }
        let len = 4096 << (self.queue_address & 7);
        let base = self.queue_address & !0xfff;
        while self.queue_head != self.queue_tail {
            let at = GuestAddress(base + self.queue_head);
            let read = self.ram.read_obj::<[u64; 2]>(at);
            let done = read.is_ok_and(|d| self.execute(d));
            if !done {
                self.fault_status |= IQE;
                self.fault_event.raise(&self.irq);
                return;
            }
            self.queue_head = (self.queue_head + 16) % len;
        }
    }

    /// Carries out the invalidation descriptor `[lo, hi]`; false if it is
    /// not one.
    fn execute(&mut self, [lo, hi]: [u64; 2]) -> bool {
        let granularity = (lo >> 4) & 3;
        let domain = (lo >> 16) as u16;
        match (lo & 0xf, granularity) {
            // Context-cache.
            (1, 1) => self.invalidate(Scope::All, true),
            (1, 2) => self.invalidate(Scope::Domain(domain), true),
            (1, 3) => self.invalidate(function_scope(lo >> 32), true),
            // IOTLB.
            (2, 1) => self.invalidate(Scope::All, false),
            (2, 2) => self.invalidate(Scope::Domain(domain), false),
            (2, 3) if hi & 0x3f <= MAMV => self.invalidate(page_scope(domain, hi), false),
            // Device-TLB and interrupt entry cache: there are none.
            (3 | 4, _) => {}
            // Invalidation wait.
            (5, _) => {
                if lo & 1 << 5 != 0 {
                    let status = (lo >> 32) as u32;
                    if let Err(e) = self.ram.write_obj(status, GuestAddress(hi & !3)) {
                        warn!("VT-d: invalidation wait status at {:#x}: {e}", hi & !3);
                    }
                }
                if lo & 1 << 4 != 0 {
                    self.completion_status |= IWC;
                    self.completion_event.raise(&self.irq);
                }
            }
            _ => {
                warn!("VT-d: invalidation descriptor {lo:#x} {hi:#x}");
                return false;
            }
        }
        true
    }
}

/// The functions a Source ID and Function Mask, as a context-cache
/// invalidation gives them in bits 15:0 and 17:16, reach.
const fn function_scope(bits: u64) -> Scope {
    Scope::Functions {
        sid: bits as u16,
        mask: [0, 0b100, 0b110, 0b111][(bits >> 16) as usize & 3],
    }
}

/// The pages a page-selective invalidation of `domain` reaches: `bits`
/// has the address in 63:12, and the address mask in 5:0.
const fn page_scope(domain: u16, bits: u64) -> Scope {
    let len = 4096 << (bits & 0x3f);
    let start = bits & !0xfff & !(len - 1);
    Scope::Pages {
        domain,
        range: (start, start + len),
    }
}

const fn mapping(iova: u64, p: &Page) -> Mapping {
    Mapping {
        iova,
        len: p.len,
        gpa: p.gpa,
        perm: p.perm,
    }
}

/// Has `f` follow its tables over `range`: unmaps what changed, then maps
/// what is new.
fn update(ram: &GuestMemoryMmap, f: &mut Function, table: u64, levels: u32, range: &Range<u64>) {
    let now = tables::pages(ram, table, levels, range);
    let largest = 1 << 30;
    let was: Vec<u64> = (f.pages.range(range.start.saturating_sub(largest)..range.end))
        .filter(|&(iova, p)| iova + p.len > range.start)
        .map(|(&iova, _)| iova)
        .collect();
    for iova in was {
        if now.get(&iova) != f.pages.get(&iova) {
            f.pages.remove(&iova);
            f.requester.unmap(iova);
        }
    }
    for (iova, p) in now {
        if !f.pages.contains_key(&iova) {
            f.requester.map(mapping(iova, &p));
            f.pages.insert(iova, p);
        }
    }
}

#[cfg(test)]
mod tests;
