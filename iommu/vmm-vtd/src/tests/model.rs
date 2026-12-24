//! What each function reaches, against a model, after any sequence of what
//! a driver and the hierarchy may do: each page its domain's table mapped
//! when last invalidated, at its address and with its permissions, and
//! nothing else. Without Caching Mode, a page is as the table had it when
//! a function first needed it since.

use super::*;
use proptest::collection::vec;
use proptest::prelude::*;
use std::array;
use std::fs::File;
use std::io;
use vm_memory::GuestMemory;
use vmm_pci::dma::Mapping;

/// Pages from `IOVA`, each an entry of a table of 4 KiB pages.
const PAGES: usize = 4;
const DOMAINS: usize = 2;
const FUNCTIONS: usize = 2;
const SIDS: [u16; FUNCTIONS] = [0x0100, 0x0200];
/// A page of data in RAM starts with its own address.
const TARGETS: usize = 4;

const fn iova(page: usize) -> u64 {
    IOVA + 0x1000 * page as u64
}

const fn target(n: usize) -> u64 {
    DATA + 0x1000 * n as u64
}

/// Domain `d`'s tables, a page for each level from the top.
const fn tables(d: usize) -> u64 {
    0x2_0000 + 0x4000 * d as u64
}

const fn domain_id(d: usize) -> u64 {
    5 + d as u64
}

/// Where a page is, and whether it may be read and written.
type Page = Option<(usize, bool, bool)>;
type Table = [Page; PAGES];

#[derive(Clone, Copy, Debug)]
enum Context {
    Blocked,
    PassThrough,
    Domain(usize),
}

/// What a function reaches.
#[derive(Clone, Copy, Debug)]
enum Reach {
    Ram,
    Nothing,
    Table(usize, Table),
}

#[derive(Clone, Copy, Debug)]
enum Scope {
    Page(usize),
    /// The 2^n pages around one.
    Pages(usize, u32),
    Domain,
    All,
}

#[derive(Clone, Debug)]
enum Op {
    /// Changes a table without telling the unit.
    Entry(usize, usize, Page),
    Invalidate(usize, Scope),
    Context(usize, Context),
    Translate(bool),
    /// Another function comes to the Requester ID.
    Swap(usize),
    Reset,
}

fn page() -> impl Strategy<Value = Page> {
    let access = prop_oneof![Just((true, false)), Just((false, true)), Just((true, true))];
    prop_oneof![
        1 => Just(None),
        3 => (0..TARGETS, access).prop_map(|(to, (r, w))| Some((to, r, w))),
    ]
}

fn op() -> impl Strategy<Value = Op> {
    let scope = prop_oneof![
        (0..PAGES).prop_map(Scope::Page),
        (0..PAGES, 1..3_u32).prop_map(|(p, n)| Scope::Pages(p, n)),
        Just(Scope::Domain),
        Just(Scope::All),
    ];
    let context = prop_oneof![
        1 => Just(Context::Blocked),
        1 => Just(Context::PassThrough),
        4 => (0..DOMAINS).prop_map(Context::Domain),
    ];
    prop_oneof![
        8 => (0..DOMAINS, 0..PAGES, page()).prop_map(|(d, p, to)| Op::Entry(d, p, to)),
        6 => (0..DOMAINS, scope).prop_map(|(d, s)| Op::Invalidate(d, s)),
        3 => (0..FUNCTIONS, context).prop_map(|(f, c)| Op::Context(f, c)),
        1 => any::<bool>().prop_map(Op::Translate),
        1 => (0..FUNCTIONS).prop_map(Op::Swap),
        1 => Just(Op::Reset),
    ]
}

/// The mappings a device that does its own DMA is told of.
#[derive(Clone, Debug, Default)]
struct Told(Arc<Mutex<BTreeMap<u64, Mapping>>>);

impl dma::Mapper for Told {
    fn map(&mut self, m: &Mapping, _: &File, _: u64) -> io::Result<()> {
        assert_eq!(self.0.lock().unwrap().insert(m.iova, *m), None);
        Ok(())
    }

    fn unmap(&mut self, iova: u64, len: u64) -> io::Result<()> {
        let gone = self.0.lock().unwrap().remove(&iova);
        assert_eq!(gone.map(|m| m.len), Some(len));
        Ok(())
    }
}

struct Checked {
    caching: bool,
    vm: Vm,
    functions: [(dma::Memory, Told); FUNCTIONS],
    translating: bool,
    /// As the driver last wrote them.
    tables: [Table; DOMAINS],
    contexts: [Context; FUNCTIONS],
    reach: [Reach; FUNCTIONS],
}

fn function(ram: &GuestMemoryMmap, caching: bool) -> (dma::Memory, Told) {
    let told = Told::default();
    let mapper = caching.then(|| -> Box<dyn dma::Mapper> { Box::new(told.clone()) });
    let requester = Requester::new(ram.clone(), mapper);
    (dma::Memory::new(ram, requester), told)
}

impl Checked {
    fn new(caching: bool) -> Self {
        let vm = Vm::with(caching);
        for d in 0..DOMAINS {
            let at = tables(d);
            vm.put(at, (at + 0x1000) | RW);
            vm.put(at + 0x1000 + 8, (at + 0x2000) | RW);
            vm.put(at + 0x2000, (at + 0x3000) | RW);
        }
        for n in 0..TARGETS {
            vm.put(target(n), target(n));
        }
        for sid in SIDS {
            vm.put(ROOT + u64::from(sid >> 8) * 16, context_table(sid) | 1);
        }
        let functions = array::from_fn(|_| function(&vm.ram, caching));
        let mut c = Self {
            caching,
            vm,
            functions,
            translating: false,
            tables: [[None; PAGES]; DOMAINS],
            contexts: [Context::Blocked; FUNCTIONS],
            reach: [Reach::Ram; FUNCTIONS],
        };
        for f in 0..FUNCTIONS {
            c.write_context(f, Context::Blocked);
        }
        c.sync();
        c.vm.enable();
        c.translating = true;
        c.follow_all();
        c
    }

    fn sync(&self) {
        let functions = SIDS.iter().zip(&self.functions);
        let functions =
            functions.map(|(&sid, (mem, _))| (Bdf::from_id(sid), Arc::clone(mem.iommu())));
        self.vm.unit.sync(functions.collect());
    }

    fn write_context(&mut self, f: usize, context: Context) {
        let (lo, hi) = match context {
            Context::Blocked => (0, 0),
            Context::PassThrough => (2 << 2 | 1, 9 << 8),
            Context::Domain(d) => (tables(d) | 1, 2 | domain_id(d) << 8),
        };
        self.vm.put(context_table(SIDS[f]), lo);
        self.vm.put(context_table(SIDS[f]) + 8, hi);
        self.contexts[f] = context;
    }

    /// Has the model read function `f`'s context and its table again, or
    /// forget the table.
    fn follow(&mut self, f: usize) {
        self.reach[f] = match self.contexts[f] {
            _ if !self.translating => Reach::Ram,
            Context::Blocked => Reach::Nothing,
            Context::PassThrough => Reach::Ram,
            Context::Domain(d) if self.caching => Reach::Table(d, self.tables[d]),
            Context::Domain(d) => Reach::Table(d, [None; PAGES]),
        };
    }

    fn follow_all(&mut self) {
        (0..FUNCTIONS).for_each(|f| self.follow(f));
    }

    fn apply(&mut self, op: &Op) {
        match *op {
            Op::Entry(d, page, to) => {
                let entry = to.map_or(0, |(to, read, write)| {
                    target(to) | u64::from(read) | u64::from(write) << 1
                });
                self.vm.put(tables(d) + 0x3000 + 8 * page as u64, entry);
                self.tables[d][page] = to;
            }
            Op::Invalidate(d, scope) => self.invalidate(d, scope),
            Op::Context(f, context) => {
                self.write_context(f, context);
                self.submit([1 | 3 << 4 | u64::from(SIDS[f]) << 32, 0]);
                if self.caching {
                    self.follow(f);
                } else {
                    self.follow_all();
                }
            }
            Op::Translate(on) => {
                self.vm.write32(GCMD, QIE | if on { TE } else { 0 });
                if on != self.translating {
                    self.translating = on;
                    self.follow_all();
                }
            }
            Op::Swap(f) => {
                self.functions[f] = function(&self.vm.ram, self.caching);
                self.sync();
                self.follow(f);
            }
            Op::Reset => {
                self.vm.unit.reset();
                self.translating = false;
                self.follow_all();
                self.vm.tail = 0;
                self.vm.enable();
                self.translating = true;
                self.follow_all();
            }
        }
    }

    fn invalidate(&mut self, d: usize, scope: Scope) {
        let page_selective = 2 | 3 << 4 | domain_id(d) << 16;
        let (descriptor, pages) = match scope {
            Scope::Page(p) => ([page_selective, iova(p)], p..p + 1),
            Scope::Pages(p, n) => {
                let first = p >> n << n;
                let pages = first..(first + (1 << n)).min(PAGES);
                ([page_selective, iova(p) | u64::from(n)], pages)
            }
            Scope::Domain => ([2 | 2 << 4 | domain_id(d) << 16, 0], 0..PAGES),
            Scope::All => ([2 | 1 << 4, 0], 0..PAGES),
        };
        self.submit(descriptor);
        for reach in &mut self.reach {
            let Reach::Table(of, table) = reach else {
                continue;
            };
            if !self.caching {
                table[pages.clone()].fill(None);
            } else if *of == d || matches!(scope, Scope::All) {
                table[pages.clone()].copy_from_slice(&self.tables[*of][pages.clone()]);
            }
        }
    }

    /// Queues `descriptor`, at the start of the queue again once at its end.
    fn submit(&mut self, descriptor: [u64; 2]) {
        self.vm
            .ram
            .write_obj(descriptor, GuestAddress(QUEUE + self.vm.tail))
            .unwrap();
        self.vm.tail = (self.vm.tail + 16) % 0x1000;
        self.vm.write(IQT, self.vm.tail);
    }

    fn check(&mut self) {
        assert_eq!(self.vm.read32(FSTS + 4), 0);
        let functions = self.functions.iter().zip(&mut self.reach);
        for (f, ((mem, told), reach)) in functions.enumerate() {
            let reads = |at| mem.read_obj::<u64>(GuestAddress(at)).ok();
            let writes = |at| mem.check_range(GuestAddress(at), 8, Permissions::Write);
            for n in 0..TARGETS {
                let ram = matches!(reach, Reach::Ram);
                assert_eq!(reads(target(n)), ram.then_some(target(n)), "{f}: RAM");
                assert_eq!(writes(target(n)), ram, "{f}: RAM");
            }
            let (now, table) = match reach {
                Reach::Table(d, table) => (self.tables[*d], table),
                Reach::Ram | Reach::Nothing => ([None; PAGES], &mut [None; PAGES]),
            };
            // And the pages on either side.
            assert_eq!(reads(IOVA - 0x1000), None, "{f}");
            assert_eq!(reads(iova(PAGES)), None, "{f}");
            let mut want = BTreeMap::new();
            for (p, page) in table.iter_mut().enumerate() {
                if !self.caching && !page.is_some_and(|(_, r, _)| r) {
                    *page = now[p];
                }
                let read = page.filter(|&(_, r, _)| r).map(|(to, ..)| target(to));
                assert_eq!(reads(iova(p)), read, "{f}: page {p}");
                if !self.caching && !page.is_some_and(|(_, _, w)| w) {
                    *page = now[p];
                }
                let write = page.is_some_and(|(_, _, w)| w);
                assert_eq!(writes(iova(p)), write, "{f}: page {p}");
                if let Some((to, r, w)) = *page {
                    want.insert(iova(p), (0x1000, target(to), r, w));
                }
            }
            if matches!(reach, Reach::Ram) {
                want.insert(0, (RAM, 0, true, true));
            }
            if !self.caching {
                continue;
            }
            let told = told.0.lock().unwrap();
            let told = told.iter().map(|(&iova, m)| {
                let (r, w) = (Permissions::Read, Permissions::Write);
                (iova, (m.len, m.gpa, m.perm.allow(r), m.perm.allow(w)))
            });
            assert_eq!(told.collect::<BTreeMap<_, _>>(), want, "{f}: told");
        }
    }
}

/// Requester ID `sid`'s context table, of a bus of its own.
const fn context_table(sid: u16) -> u64 {
    0x1_0000 + ((sid as u64 >> 8) << 12)
}

proptest! {
    #[test]
    fn functions_reach_what_their_domains_map(
        caching in any::<bool>(),
        ops in vec(op(), 1..64),
    ) {
        let mut c = Checked::new(caching);
        c.check();
        for op in &ops {
            c.apply(op);
            c.check();
        }
    }
}
