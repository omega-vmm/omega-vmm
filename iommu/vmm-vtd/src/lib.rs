//! An Intel VT-d DMA remapping hardware unit: legacy root and context
//! tables, second-level page tables of 3 or 4 levels, pass-through, and
//! queued invalidation. A function's requests have it walk the tables for
//! what its IOTLB lacks, unless it has Caching Mode: the driver then
//! invalidates every entry it changes, present or not, and each function's
//! mappings follow its tables as it does. A function whose
//! context allows Device-TLBs may use Address Translation Services, and
//! Device-TLB invalidations reach its cache. It has no interrupt
//! remapping, fault recording or scalable mode.

mod tables;

use log::warn;
use pcie_link::ats;
use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::{Arc, Mutex};
use tables::{Context, Tables};
use vm_memory::{Address, Bytes, GuestAddress, GuestMemoryMmap};
use vmm_pci::dma::Requester;
use vmm_pci::{Bdf, Irq};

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
/// Caching Mode.
const CM: u64 = 1 << 7;
/// 16-bit domain IDs, 3- and 4-level tables, 48-bit
/// addresses, 2 MiB and 1 GiB pages, page-selective invalidation, one
/// fault recording register, and read and write draining.
const CAPABILITY: u64 = 6
    | 0b0110 << 8
    | 47 << 16
    | (FRCD / 16) << 24
    | 0b11 << 34
    | 1 << 39
    | MAMV << 48
    | 1 << 54
    | 1 << 55;
/// Coherent page walks, queued invalidation, Device-TLBs and pass-through.
const EXTENDED_CAPABILITY: u64 = 1 | 1 << 1 | 1 << 2 | 1 << 6 | (IVA / 16) << 8;
const ADDRESS_BITS: u32 = 48;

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
/// Every IOVA.
const ALL: Range<u64> = 0..u64::MAX;

/// FECTL's and IECTL's Interrupt Mask and Interrupt Pending.
const IM: u32 = 1 << 31;
const IP: u32 = 1 << 30;

/// An event interrupt, masked from reset.
#[derive(Debug, Default)]
struct Event {
    unmasked: bool,
    pending: bool,
    data: u32,
    addr: u64,
}

impl Event {
    const fn control(&self) -> u32 {
        let masked = if self.unmasked { 0 } else { IM };
        let pending = if self.pending { IP } else { 0 };
        masked | pending
    }

    fn set_control(&mut self, value: u32, irq: &Irq) {
        self.unmasked = value & IM == 0;
        if self.unmasked && self.pending {
            self.pending = false;
            irq.msi(self.addr, self.data);
        }
    }

    fn raise(&mut self, irq: &Irq) {
        if self.unmasked {
            irq.msi(self.addr, self.data);
        } else {
            self.pending = true;
        }
    }
}

/// The contexts an invalidation reaches.
#[derive(Clone, Copy, Debug)]
enum Contexts {
    All,
    Domain(u16),
    /// The functions whose Requester IDs match `sid` outside `mask`.
    Functions {
        sid: u16,
        mask: u16,
    },
}

/// The translations an IOTLB invalidation reaches.
#[derive(Clone, Debug)]
enum Translations {
    All,
    Domain(u16),
    Pages { domain: u16, range: Range<u64> },
}

/// A function the unit translates, and its context when last read.
#[derive(Debug)]
struct Function {
    requester: Arc<Requester>,
    context: Context,
}

/// A DMA remapping hardware unit; the registers are `SIZE` bytes.
#[derive(Debug)]
pub struct RemappingUnit(Mutex<State>);

#[derive(Debug)]
struct State {
    ram: GuestMemoryMmap,
    irq: Irq,
    caching: bool,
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
    /// `irq`. A function with a `dma::Mapper` needs `caching`, Caching Mode,
    /// to hear of mappings before it uses them; it costs an invalidation for
    /// each page mapped.
    pub fn new(ram: GuestMemoryMmap, irq: Irq, caching: bool) -> Self {
        Self(Mutex::new(State::new(ram, irq, caching)))
    }

    /// As at power on: translation off, of the same functions.
    pub fn reset(&self) {
        let mut s = self.0.lock().unwrap();
        let functions = std::mem::take(&mut s.functions);
        *s = State::new(s.ram.clone(), s.irq.clone(), s.caching);
        s.functions = functions;
        s.invalidate_contexts(Contexts::All);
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
            if !s.functions.contains_key(&sid) {
                let context = s.context(sid);
                s.functions.insert(sid, Function { requester, context });
                s.follow(sid);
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
    fn new(ram: GuestMemoryMmap, irq: Irq, caching: bool) -> Self {
        Self {
            ram,
            irq,
            caching,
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
        }
    }

    /// The 8 bytes of registers at `at`.
    fn register(&self, at: u64) -> u64 {
        let pair = |lo: u32, hi: u32| u64::from(hi) << 32 | u64::from(lo);
        match at {
            VER => VERSION,
            CAP => CAPABILITY | if self.caching { CM } else { 0 },
            ECAP => EXTENDED_CAPABILITY,
            GCMD => pair(0, self.status),
            RTADDR => self.root_table,
            CCMD => self.context_command,
            FSTS => pair(0, self.fault_status),
            FECTL => pair(self.fault_event.control(), self.fault_event.data),
            FEADDR => self.fault_event.addr,
            IQH => self.queue_head,
            IQT => self.queue_tail,
            IQA => self.queue_address,
            ICS => pair(0, self.completion_status),
            IECTL => pair(self.completion_event.control(), self.completion_event.data),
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
                self.context_command = merge(self.context_command);
                if self.context_command & ICC != 0 {
                    self.context_command_done();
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
                self.iotlb_command = merge(self.iotlb_command);
                if self.iotlb_command & IVT != 0 {
                    self.iotlb_command_done();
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
            self.invalidate_contexts(Contexts::All);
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

    /// Has `sid` reach what its cached context does.
    fn follow(&self, sid: u16) {
        let f = &self.functions[&sid];
        if !self.caching && self.status & (TE | SRTP) == TE | SRTP {
            return f.requester.follow(Box::new(Tables {
                ram: self.ram.clone(),
                root: self.root,
                sid,
            }));
        }
        let mut device_tlb = false;
        match f.context {
            Context::Off | Context::PassThrough { .. } => f.requester.bypass(),
            Context::Blocked => f.requester.set([]),
            Context::Translated {
                table,
                levels,
                device_tlb: d,
                ..
            } => {
                f.requester
                    .set(tables::mappings(&self.ram, table, levels, &ALL));
                device_tlb = d;
            }
        }
        f.requester.set_ats(device_tlb);
    }

    /// Reads the contexts `scope` reaches again, and their tables.
    fn invalidate_contexts(&mut self, scope: Contexts) {
        let sids: Vec<u16> = self.functions.keys().copied().collect();
        for sid in sids {
            let now = self.context(sid);
            let f = self.functions.get_mut(&sid).expect("listed");
            let reached = match scope {
                // The driver need not tell of a context's becoming present,
                // so the one last read may not be the one in use.
                _ if !self.caching => true,
                Contexts::All => true,
                Contexts::Domain(d) => [f.context, now].iter().any(|c| c.domain() == Some(d)),
                Contexts::Functions { sid: s, mask } => sid & !mask == s & !mask,
            };
            if reached {
                f.context = now;
                self.follow(sid);
            }
        }
    }

    /// Reads the tables again where `scope` reaches.
    fn invalidate_iotlb(&self, scope: &Translations) {
        for f in self.functions.values() {
            if !self.caching {
                // In whatever domain: as with contexts.
                f.requester.invalidate(match scope {
                    Translations::Pages { range, .. } => range,
                    Translations::All | Translations::Domain(_) => &ALL,
                });
                continue;
            }
            let Context::Translated {
                domain,
                table,
                levels,
                ..
            } = f.context
            else {
                continue;
            };
            let range = match scope {
                Translations::All => ALL,
                Translations::Domain(d) if *d == domain => ALL,
                Translations::Pages { domain: d, range } if *d == domain => range.clone(),
                Translations::Domain(_) | Translations::Pages { .. } => continue,
            };
            let mappings = tables::mappings(&self.ram, table, levels, &range);
            f.requester.update(&range, mappings);
        }
    }

    /// Carries out the context-cache invalidation CCMD asks for.
    fn context_command_done(&mut self) {
        let command = self.context_command;
        let granularity = (command >> 61) & 3;
        self.invalidate_contexts(match granularity {
            2 => Contexts::Domain(command as u16),
            3 => functions(command >> 16),
            _ => Contexts::All,
        });
        self.context_command = command & !(ICC | 3 << 59) | granularity.max(1) << 59;
    }

    /// Carries out the IOTLB invalidation the IOTLB register asks for.
    fn iotlb_command_done(&mut self) {
        let command = self.iotlb_command;
        let granularity = (command >> 60) & 3;
        let domain = (command >> 32) as u16;
        self.invalidate_iotlb(&match granularity {
            2 => Translations::Domain(domain),
            3 => pages(domain, self.invalidate_address),
            _ => Translations::All,
        });
        self.iotlb_command = command & !(IVT | 3 << 57) | granularity.max(1) << 57;
    }

    /// Carries out the descriptors from the head of the invalidation queue
    /// to its tail.
    fn run_queue(&mut self) {
        if self.status & QIE == 0 || self.fault_status & IQE != 0 {
            return;
        }
        let len = 4096 << (self.queue_address & 7);
        let base = GuestAddress(self.queue_address & !0xfff);
        while self.queue_head != self.queue_tail {
            let at = base.checked_add(self.queue_head);
            let read = at.and_then(|at| self.ram.read_obj::<[u64; 2]>(at).ok());
            // The head never comes to a tail outside the queue.
            let done = self.queue_tail < len && read.is_some_and(|d| self.execute(d));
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
            (1, 1) => self.invalidate_contexts(Contexts::All),
            (1, 2) => self.invalidate_contexts(Contexts::Domain(domain)),
            (1, 3) => self.invalidate_contexts(functions(lo >> 32)),
            // IOTLB.
            (2, 1) => self.invalidate_iotlb(&Translations::All),
            (2, 2) => self.invalidate_iotlb(&Translations::Domain(domain)),
            (2, 3) if hi & 0x3f <= MAMV => self.invalidate_iotlb(&pages(domain, hi)),
            (3, _) => self.invalidate_device_tlb((lo >> 32) as u16, hi),
            // Interrupt entry cache: there is none.
            (4, _) => {}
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

    /// `bits` is an Invalidate Request's address field, but with S in bit 0.
    fn invalidate_device_tlb(&self, sid: u16, bits: u64) {
        let Some(f) = self.functions.get(&sid) else {
            return;
        };
        let (addr, size) = match ats::decode_range(bits & !0xfff | (bits & 1) << 11) {
            (_, size) if size == 0 || size > 1 << ADDRESS_BITS => (0, 1 << ADDRESS_BITS),
            range => range,
        };
        let function = Bdf::from_id(sid);
        if let Err(e) = f.requester.invalidate_device_tlb(function, addr, size) {
            warn!("VT-d: Device-TLB invalidation of {function}: {e}");
        }
    }
}

/// The functions a Source ID and Function Mask, as a context-cache
/// invalidation gives them in bits 15:0 and 17:16, reach.
const fn functions(bits: u64) -> Contexts {
    Contexts::Functions {
        sid: bits as u16,
        mask: [0, 0b100, 0b110, 0b111][(bits >> 16) as usize & 3],
    }
}

/// The pages a page-selective invalidation of `domain` reaches: `bits`
/// has the address in 63:12, and the address mask in 5:0. All of them for
/// a mask past `MAMV`.
const fn pages(domain: u16, bits: u64) -> Translations {
    let mask = bits & 0x3f;
    if mask > MAMV {
        return Translations::Domain(domain);
    }
    let len = 4096 << mask;
    let start = bits & !(len - 1);
    Translations::Pages {
        domain,
        range: start..start.saturating_add(len),
    }
}

#[cfg(test)]
mod tests;
