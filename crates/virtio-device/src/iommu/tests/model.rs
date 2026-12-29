//! What each endpoint reaches, and the status of each request, against a
//! model, after any sequence of what a driver and the hierarchy may do.

use super::*;
use proptest::collection::vec;
use proptest::prelude::*;
use std::array;
use std::fs::File;
use vm_memory::GuestMemory;

const EPS: [u32; 2] = [EP, EP2];
const DOMAINS: u32 = 3;
/// Pages from `IOVA`, one more than a domain may map.
const PAGES: usize = MAPPINGS + 1;
/// Mappings are of pages of RAM from here; each page of it starts with its
/// own address.
const DATA: u64 = 0x1_0000;

const fn iova(page: usize) -> u64 {
    IOVA + PAGE * page as u64
}

const fn target(page: usize) -> u64 {
    DATA + PAGE * page as u64
}

/// `len` pages from `at`, at those from `to`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Pages {
    at: usize,
    len: usize,
    to: usize,
    flags: u32,
}

#[derive(Clone, Debug, Default)]
struct ModelDomain {
    bypass: bool,
    mappings: Vec<Pages>,
}

#[derive(Clone, Debug)]
enum Op {
    Attach(u32, usize, bool),
    Detach(u32, usize),
    Map(u32, Pages),
    /// `len` pages from `at`.
    Unmap(u32, usize, usize),
    Bypass(bool),
    /// The function at the endpoint goes, or another comes.
    Plug(usize, bool),
    Reset,
}

fn op() -> impl Strategy<Value = Op> {
    let pages = (0..PAGES, 1..4_usize, 0..4_usize, 0..4_u32)
        .prop_map(|(at, len, to, flags)| Pages { at, len, to, flags });
    let ep = 0..EPS.len();
    prop_oneof![
        3 => (0..DOMAINS, ep.clone(), prop::bool::weighted(0.2))
            .prop_map(|(d, ep, bypass)| Op::Attach(d, ep, bypass)),
        1 => (0..DOMAINS, ep.clone()).prop_map(|(d, ep)| Op::Detach(d, ep)),
        12 => (0..DOMAINS, pages).prop_map(|(d, p)| Op::Map(d, p)),
        4 => (0..DOMAINS, 0..PAGES, 1..6_usize).prop_map(|(d, at, len)| Op::Unmap(d, at, len)),
        1 => any::<bool>().prop_map(Op::Bypass),
        1 => (ep, any::<bool>()).prop_map(|(ep, new)| Op::Plug(ep, new)),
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
    iommu: Iommu,
    ram: GuestMemoryMmap,
    functions: [Option<(dma::Memory, Told)>; EPS.len()],
    attached: [Option<u32>; EPS.len()],
    domains: BTreeMap<u32, ModelDomain>,
    bypass: bool,
}

fn function(ram: &GuestMemoryMmap) -> (dma::Memory, Told) {
    let told = Told::default();
    let requester = Requester::new(ram.clone(), Some(Box::new(told.clone())));
    (dma::Memory::new(ram, requester), told)
}

impl Checked {
    fn new() -> Self {
        let ram = guest_ram::shared(std::slice::from_ref(&(0..RAM))).unwrap();
        for n in 0..8 {
            ram.write_obj(target(n), GuestAddress(target(n))).unwrap();
        }
        let c = Self {
            iommu: Iommu::new(Arc::new(Endpoints::new(MSI, MAPPINGS))),
            functions: array::from_fn(|_| Some(function(&ram))),
            ram,
            attached: [None; EPS.len()],
            domains: BTreeMap::new(),
            bypass: true,
        };
        c.sync();
        c
    }

    fn sync(&self) {
        let functions = EPS.iter().zip(&self.functions);
        let present = functions.filter_map(|(&ep, f)| {
            let (mem, _) = f.as_ref()?;
            Some((Bdf::from_id(ep as u16), Arc::clone(mem.iommu())))
        });
        self.iommu.0.sync(present.collect());
    }

    fn leave(&mut self, ep: usize) {
        if let Some(d) = self.attached[ep].take()
            && !self.attached.contains(&Some(d))
        {
            self.domains.remove(&d);
        }
    }

    /// The status the request is to have.
    fn apply(&mut self, op: &Op) {
        let range = |at, len| (iova(at), iova(at + len) - 1);
        let (request, want) = match *op {
            Op::Attach(d, ep, bypass) => {
                let flags = if bypass { ATTACH_F_BYPASS } else { 0 };
                (attach(d, EPS[ep], flags), self.attach(d, ep, bypass))
            }
            Op::Detach(d, ep) => (detach(d, EPS[ep]), self.detach(d, ep)),
            Op::Map(d, p) => (
                map(d, range(p.at, p.len), target(p.to), p.flags),
                self.map(d, p),
            ),
            Op::Unmap(d, at, len) => (unmap(d, range(at, len)), self.unmap(d, at, len)),
            Op::Bypass(on) => {
                self.iommu
                    .write_config(config::BYPASS as u64, &[u8::from(on)]);
                self.bypass = on;
                return;
            }
            Op::Plug(ep, new) => {
                self.functions[ep] = new.then(|| function(&self.ram));
                return self.sync();
            }
            Op::Reset => {
                self.iommu.reset();
                self.attached = [None; EPS.len()];
                self.domains.clear();
                return;
            }
        };
        assert_eq!(status(&self.iommu, &request), want);
    }

    /// 5.13.6.3
    fn attach(&mut self, d: u32, ep: usize, bypass: bool) -> u8 {
        if self.functions[ep].is_none() {
            return S_NOENT;
        }
        if self.domains.get(&d).is_some_and(|d| d.bypass != bypass) {
            return S_INVAL;
        }
        if self.attached[ep] != Some(d) {
            self.leave(ep);
            self.attached[ep] = Some(d);
            self.domains.entry(d).or_default().bypass = bypass;
        }
        S_OK
    }

    /// 5.13.6.4
    fn detach(&mut self, d: u32, ep: usize) -> u8 {
        match self.attached[ep] {
            None if self.functions[ep].is_none() => S_NOENT,
            at if at != Some(d) => S_INVAL,
            _ => {
                self.leave(ep);
                S_OK
            }
        }
    }

    /// 5.13.6.5
    fn map(&mut self, d: u32, p: Pages) -> u8 {
        let Some(d) = self.domains.get_mut(&d) else {
            return S_NOENT;
        };
        let overlaps = |m: &Pages| m.at < p.at + p.len && p.at < m.at + m.len;
        if d.bypass || d.mappings.iter().any(overlaps) {
            S_INVAL
        } else if d.mappings.len() == MAPPINGS {
            S_NOMEM
        } else {
            d.mappings.push(p);
            S_OK
        }
    }

    /// 5.13.6.6
    fn unmap(&mut self, d: u32, at: usize, len: usize) -> u8 {
        let Some(d) = self.domains.get_mut(&d) else {
            return S_NOENT;
        };
        if d.bypass {
            return S_INVAL;
        }
        let pages = at..at + len;
        let within = |m: &Pages| (m.at..m.at + m.len).filter(|p| pages.contains(p)).count();
        if d.mappings.iter().any(|m| ![0, m.len].contains(&within(m))) {
            return S_RANGE;
        }
        d.mappings.retain(|m| within(m) == 0);
        S_OK
    }

    fn check(&self) {
        for (ep, function) in self.functions.iter().enumerate() {
            let Some((mem, told)) = function else {
                continue;
            };
            let domain = self.attached[ep].map(|d| &self.domains[&d]);
            let bypass = domain.map_or(self.bypass, |d| d.bypass);
            let mappings = domain.map_or(&[][..], |d| &d.mappings);
            let reads = |at| mem.read_obj::<u64>(GuestAddress(at)).ok();
            let writes = |at| mem.check_range(GuestAddress(at), 8, Permissions::Write);

            assert_eq!(reads(DATA), bypass.then_some(DATA), "{ep}: RAM");
            assert_eq!(writes(DATA), bypass, "{ep}: RAM");
            for p in 0..PAGES + 4 {
                let m = mappings.iter().find(|m| (m.at..m.at + m.len).contains(&p));
                let allows = |flag| m.filter(|m| m.flags & flag != 0);
                let read = allows(MAP_F_READ).map(|m| target(m.to + p - m.at));
                assert_eq!(reads(iova(p)), read, "{ep}: page {p}");
                let write = allows(MAP_F_WRITE).is_some();
                assert_eq!(writes(iova(p)), write, "{ep}: page {p}");
            }

            let mut want: BTreeMap<u64, (u64, u64)> = mappings
                .iter()
                .filter(|m| m.flags != 0)
                .map(|m| (iova(m.at), (PAGE * m.len as u64, target(m.to))))
                .collect();
            if bypass {
                want.insert(0, (RAM, 0));
            }
            let told = told.0.lock().unwrap();
            let told = told.iter().map(|(&iova, m)| (iova, (m.len, m.gpa)));
            assert_eq!(told.collect::<BTreeMap<_, _>>(), want, "{ep}: told");
        }
    }
}

proptest! {
    #[test]
    fn endpoints_reach_what_their_domains_map(ops in vec(op(), 1..64)) {
        let mut c = Checked::new();
        c.check();
        for op in &ops {
            c.apply(op);
            c.check();
        }
    }
}
