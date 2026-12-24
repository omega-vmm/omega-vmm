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

/// Pages from `IOVA`, each an entry of a table of 4 KiB pages, unless a
/// 2 MiB page takes the table's place.
const PAGES: usize = 4;
const DOMAINS: usize = 2;
const FUNCTIONS: usize = 2;
const SIDS: [u16; FUNCTIONS] = [0x0100, 0x0200];
/// A page of data in RAM starts with its own address.
const TARGETS: usize = 4;
const LARGE: u64 = 0x20_0000;

const fn iova(page: usize) -> u64 {
    IOVA + 0x1000 * page as u64
}

const fn target(n: usize) -> u64 {
    DATA + 0x1000 * n as u64
}

/// A 2 MiB page of RAM; the first `PAGES` pages of it are pages of data.
const fn large_target(n: usize) -> u64 {
    LARGE * (1 + n as u64)
}

/// Domain `d`'s tables, a page for each level from the top.
const fn tables(d: usize) -> u64 {
    0x2_0000 + 0x4000 * d as u64
}

const fn domain_id(d: usize) -> u64 {
    5 + d as u64
}

/// Which target a page is at, and whether it may be read and written.
type Page = Option<(usize, bool, bool)>;

/// A domain's tables: of 4 KiB pages, or a 2 MiB page in place of them.
#[derive(Clone, Copy, Debug, Default)]
struct Tables {
    pages: [Page; PAGES],
    large: Page,
}

/// A translation of a page: its address, whether it may be read and
/// written, and whether a 2 MiB page gives it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Entry {
    at: u64,
    read: bool,
    write: bool,
    large: bool,
}

type Table = [Option<Entry>; PAGES];

impl Tables {
    fn entries(&self) -> Table {
        array::from_fn(|p| {
            let (page, large) = match self.large {
                Some(_) => (self.large, true),
                None => (self.pages[p], false),
            };
            page.map(|(to, read, write)| Entry {
                at: if large {
                    large_target(to) + 0x1000 * p as u64
                } else {
                    target(to)
                },
                read,
                write,
                large,
            })
        })
    }
}

/// Forgets `pages` of `cached`, and all of a 2 MiB page they are in, then
/// caches what `now` has there, all of a 2 MiB page again.
fn replace(cached: &mut Table, pages: Range<usize>, now: &Table) {
    let is_large = |e: &Option<Entry>| e.is_some_and(|e| e.large);
    if cached[pages.clone()].iter().any(is_large) {
        *cached = [None; PAGES];
    }
    if now[pages.clone()].iter().any(is_large) {
        *cached = *now;
    } else {
        cached[pages.clone()].copy_from_slice(&now[pages]);
    }
}

#[derive(Clone, Copy, Debug)]
enum Context {
    Blocked,
    PassThrough,
    /// And whether the function may use ATS.
    Domain(usize, bool),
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
    /// Puts a 2 MiB page in place of a table, or the table back.
    Large(usize, Page),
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
        4 => (0..DOMAINS, any::<bool>()).prop_map(|(d, ats)| Context::Domain(d, ats)),
    ];
    prop_oneof![
        8 => (0..DOMAINS, 0..PAGES, page()).prop_map(|(d, p, to)| Op::Entry(d, p, to)),
        3 => (0..DOMAINS, page()).prop_map(|(d, to)| {
            Op::Large(d, to.map(|(to, r, w)| (to % 2, r, w)))
        }),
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
    tables: [Tables; DOMAINS],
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
        for n in 0..2 {
            for p in 0..PAGES {
                let at = large_target(n) + 0x1000 * p as u64;
                vm.put(at, at);
            }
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
            tables: [Tables::default(); DOMAINS],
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
            Context::Domain(d, ats) => (tables(d) | u64::from(ats) << 2 | 1, 2 | domain_id(d) << 8),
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
            Context::Domain(d, _) if self.caching => Reach::Table(d, self.tables[d].entries()),
            Context::Domain(d, _) => Reach::Table(d, [None; PAGES]),
        };
    }

    fn follow_all(&mut self) {
        (0..FUNCTIONS).for_each(|f| self.follow(f));
    }

    fn apply(&mut self, op: &Op) {
        match *op {
            Op::Entry(d, page, to) => {
                let entry = to.map_or(0, |(to, r, w)| target(to) | permissions(r, w));
                self.vm.put(tables(d) + 0x3000 + 8 * page as u64, entry);
                self.tables[d].pages[page] = to;
            }
            Op::Large(d, to) => {
                let entry = match to {
                    Some((to, r, w)) => large_target(to) | 1 << 7 | permissions(r, w),
                    None => (tables(d) + 0x3000) | RW,
                };
                self.vm.put(tables(d) + 0x2000, entry);
                self.tables[d].large = to;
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
                replace(table, pages.clone(), &[None; PAGES]);
            } else if *of == d || matches!(scope, Scope::All) {
                replace(table, pages.clone(), &self.tables[*of].entries());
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
            let ats = self.translating && matches!(self.contexts[f], Context::Domain(_, true));
            assert_eq!(mem.iommu().ats(), ats, "{f}: ATS");
            let (now, table) = match reach {
                Reach::Table(d, table) => (self.tables[*d].entries(), table),
                Reach::Ram | Reach::Nothing => ([None; PAGES], &mut [None; PAGES]),
            };
            // And the pages on either side.
            assert_eq!(reads(IOVA - 0x1000), None, "{f}");
            assert_eq!(reads(IOVA + LARGE), None, "{f}");
            for p in 0..PAGES {
                if !self.caching && !table[p].is_some_and(|e| e.read) {
                    replace(table, p..p + 1, &now);
                }
                let read = table[p].filter(|e| e.read).map(|e| e.at);
                assert_eq!(reads(iova(p)), read, "{f}: page {p}");
                if !self.caching && !table[p].is_some_and(|e| e.write) {
                    replace(table, p..p + 1, &now);
                }
                let write = table[p].is_some_and(|e| e.write);
                assert_eq!(writes(iova(p)), write, "{f}: page {p}");
                let translation = mem.iommu().translation(iova(p));
                let translation = translation.map(|(at, perm)| (at, access(perm)));
                let entry = table[p].map(|e| (e.at, (e.read, e.write)));
                assert_eq!(translation, entry, "{f}: page {p} by ATS");
            }
            let mut want = BTreeMap::new();
            for (p, e) in table.iter().enumerate() {
                match e {
                    Some(e) if e.large => {
                        let at = e.at - 0x1000 * p as u64;
                        want.insert(IOVA, (LARGE, at, (e.read, e.write)));
                    }
                    Some(e) => {
                        want.insert(iova(p), (0x1000, e.at, (e.read, e.write)));
                    }
                    None => {}
                }
            }
            if matches!(reach, Reach::Ram) {
                want.insert(0, (RAM, 0, (true, true)));
            }
            if !self.caching {
                continue;
            }
            let told = told.0.lock().unwrap();
            let told = (told.iter()).map(|(&iova, m)| (iova, (m.len, m.gpa, access(m.perm))));
            assert_eq!(told.collect::<BTreeMap<_, _>>(), want, "{f}: told");
        }
    }
}

const fn permissions(read: bool, write: bool) -> u64 {
    read as u64 | (write as u64) << 1
}

fn access(perm: Permissions) -> (bool, bool) {
    (
        perm.allow(Permissions::Read),
        perm.allow(Permissions::Write),
    )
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
