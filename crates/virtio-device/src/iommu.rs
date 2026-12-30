//! virtio-iommu (virtio 1.4, 5.13). Its endpoints are the functions below
//! root ports with `iommu=on`, by Requester ID, as the VIOT table tells the
//! guest; the fabric keeps `Endpoints` told which functions those are.

use super::{Handler, Poll, VirtioDevice, Virtqueue, Workers, read};
use event::epoll::EventSet;
use log::warn;
use pci::Bdf;
use pci::dma::{Mapping, Requester};
use seccomp::Thread;
use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::ops::RangeInclusive;
use std::sync::{Arc, Mutex};
use virtio_bindings::virtio_ids::VIRTIO_ID_IOMMU;
use virtio_spec::features::bit;
use virtio_spec::iommu::{
    ATTACH_F_BYPASS, ATTACH_LEN, DETACH_LEN, F_BYPASS_CONFIG, F_INPUT_RANGE, F_MAP_UNMAP, F_MMIO,
    F_PROBE, MAP_F_MMIO, MAP_F_READ, MAP_F_WRITE, MAP_LEN, PROBE_LEN, PROBE_T_RESV_MEM,
    RESV_MEM_LEN, RESV_MEM_T_MSI, S_DEVERR, S_INVAL, S_NOENT, S_NOMEM, S_OK, S_RANGE, T_ATTACH,
    T_DETACH, T_MAP, T_PROBE, T_UNMAP, TAIL_LEN, UNMAP_LEN, config,
};
use vm_memory::Permissions;

/// The request queue, and the event queue, where the device reports no
/// faults.
const QUEUE_SIZES: [u16; 2] = [256; 2];
const PAGE: u64 = 4096;
/// The addresses 4-level paging translates.
const INPUT: RangeInclusive<u64> = 0..=(1 << 48) - 1;
const PROBE_SIZE: usize = 64;
pub(super) const FEATURES: u64 =
    bit(F_INPUT_RANGE) | bit(F_MAP_UNMAP) | bit(F_PROBE) | bit(F_MMIO) | bit(F_BYPASS_CONFIG);

/// A virtio IOMMU.
pub struct Iommu(Arc<Endpoints>);

impl fmt::Debug for Iommu {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("virtio-iommu")
    }
}

impl Iommu {
    pub const fn new(endpoints: Arc<Endpoints>) -> Self {
        Self(endpoints)
    }
}

impl VirtioDevice for Iommu {
    fn name(&self) -> String {
        "virtio-iommu".to_owned()
    }

    fn device_type(&self) -> u32 {
        VIRTIO_ID_IOMMU
    }

    fn class_code(&self) -> u32 {
        0x08_0600
    }

    fn features(&self) -> u64 {
        FEATURES
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &QUEUE_SIZES
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        let mut c = [0; config::LEN];
        let mut put = |at: usize, v: &[u8]| c[at..at + v.len()].copy_from_slice(v);
        put(config::PAGE_SIZE_MASK, &(!(PAGE - 1)).to_le_bytes());
        put(config::INPUT_RANGE, &INPUT.start().to_le_bytes());
        put(config::INPUT_RANGE + 8, &INPUT.end().to_le_bytes());
        put(config::PROBE_SIZE, &(PROBE_SIZE as u32).to_le_bytes());
        put(config::BYPASS, &[u8::from(self.0.lock().bypass)]);
        read(&c, offset, data);
    }

    fn write_config(&mut self, offset: u64, data: &[u8]) {
        if offset == config::BYPASS as u64
            && let Some(b) = data.first()
        {
            self.0.set_bypass(b & 1 != 0);
        }
    }

    fn activate(
        &mut self,
        _features: u64,
        queues: Vec<Virtqueue>,
        workers: &mut Workers,
    ) -> io::Result<()> {
        let [requests, _events] = <[Virtqueue; 2]>::try_from(queues).expect("two queues");
        let handler = Requests {
            vq: requests,
            endpoints: Arc::clone(&self.0),
        };
        workers.spawn(Thread::Iommu, "iommu".into(), handler)
    }

    /// Detaches every endpoint (5.13.5).
    fn reset(&mut self) {
        let mut s = self.0.lock();
        s.attached.clear();
        s.domains.clear();
        s.requesters.values().for_each(|r| unattached(r, s.bypass));
    }
}

struct Requests {
    vq: Virtqueue,
    endpoints: Arc<Endpoints>,
}

impl Requests {
    fn serve(&mut self) -> bool {
        let endpoints = &self.endpoints;
        let served = self.vq.serve(usize::MAX, |vq, chain| {
            let mut req = vec![0; chain.readable_len().min(PROBE_LEN as u64) as usize];
            vq.read(&chain, 0, &mut req)?;
            let reply = endpoints.request(&req, chain.writable_len() as usize);
            let n = match reply {
                Some(r) => vq.write(&chain, 0, &r)?,
                None => 0,
            };
            vq.add_used(chain.head, n as u32)
        });
        self.vq.guard(Virtqueue::signal);
        served
    }
}

impl Handler for Requests {
    fn start(&mut self, poll: &Poll) {
        poll.watch(&*self.vq.kick, 0, EventSet::IN);
    }

    fn event(&mut self, _token: u64, _events: EventSet, _poll: &Poll) {
        self.vq.take_notifications();
    }

    /// The driver waits for each answer without sleeping.
    fn work(&mut self, _poll: &Poll) -> bool {
        self.serve()
    }

    fn rest(&mut self) -> bool {
        self.vq.rest()
    }

    fn idle(&self) -> bool {
        !self.vq.kicked()
    }
}

/// The endpoints, and the domains the driver attaches them to.
#[derive(Debug)]
pub struct Endpoints(Mutex<State>);

#[derive(Debug)]
struct State {
    /// Where a write is an MSI, which no mapping may cover.
    msi: RangeInclusive<u64>,
    /// Whether an endpoint attached to no domain reaches guest RAM at its
    /// own addresses, rather than nothing.
    bypass: bool,
    requesters: BTreeMap<u32, Arc<Requester>>,
    /// The domain each endpoint is attached to.
    attached: BTreeMap<u32, u32>,
    domains: BTreeMap<u32, Domain>,
    /// Of each domain.
    mappings_max: usize,
}

#[derive(Debug)]
struct Domain {
    bypass: bool,
    mappings: BTreeMap<u64, Mapping>,
}

fn unattached(r: &Requester, bypass: bool) {
    if bypass {
        r.bypass();
    } else {
        r.set([]);
    }
}

impl Endpoints {
    /// None yet, bypassing; writes to `msi` are MSIs, and a domain has up
    /// to `mappings_max` mappings.
    pub const fn new(msi: RangeInclusive<u64>, mappings_max: usize) -> Self {
        Self(Mutex::new(State {
            msi,
            bypass: true,
            requesters: BTreeMap::new(),
            attached: BTreeMap::new(),
            domains: BTreeMap::new(),
            mappings_max,
        }))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.lock().unwrap()
    }

    /// Makes the functions behind the endpoints `now`. An endpoint stays
    /// attached until the driver detaches it, as a hardware IOMMU keeps a
    /// Requester ID's context whatever answers to it: a function that
    /// comes to an attached endpoint reaches its domain.
    pub fn sync(&self, now: Vec<(Bdf, Arc<Requester>)>) {
        let now: BTreeMap<u32, Arc<Requester>> = now
            .into_iter()
            .map(|(at, r)| (u32::from(at.id()), r))
            .collect();
        let mut s = self.lock();
        let stale: Vec<u32> = (s.requesters.iter())
            .filter(|&(ep, r)| now.get(ep).is_none_or(|n| !Arc::ptr_eq(n, r)))
            .map(|(&ep, _)| ep)
            .collect();
        for ep in stale {
            if let Some(r) = s.requesters.remove(&ep) {
                unattached(&r, s.bypass);
            }
        }
        for (ep, r) in now {
            if !s.requesters.contains_key(&ep) {
                s.translate(ep, &r);
                s.requesters.insert(ep, r);
            }
        }
    }

    fn set_bypass(&self, on: bool) {
        let mut s = self.lock();
        s.bypass = on;
        let s = &*s;
        for (ep, r) in &s.requesters {
            if !s.attached.contains_key(ep) {
                unattached(r, on);
            }
        }
    }

    /// Serves a request whose device-readable bytes are `req`, with `room`
    /// device-writable ones; what to write there, or nothing for a request
    /// it cannot even answer.
    fn request(&self, req: &[u8], room: usize) -> Option<Vec<u8>> {
        let kind = *req.first()?;
        let len = match kind {
            T_ATTACH => ATTACH_LEN,
            T_DETACH => DETACH_LEN,
            T_MAP => MAP_LEN,
            T_UNMAP => UNMAP_LEN,
            T_PROBE => PROBE_LEN,
            _ => return None,
        };
        let props_len = match room.checked_sub(TAIL_LEN)? {
            n if kind == T_PROBE => n,
            _ => 0,
        };
        if props_len > PROBE_SIZE {
            return None;
        }
        let mut reply = vec![0; props_len + TAIL_LEN];
        let (props, tail) = reply.split_at_mut(props_len);
        let u32_at = |at: usize| u32::from_le_bytes(req[at..at + 4].try_into().unwrap());
        let u64_at = |at: usize| u64::from_le_bytes(req[at..at + 8].try_into().unwrap());
        let mut s = self.lock();
        tail[0] = if req.len() < len {
            S_INVAL
        } else {
            match kind {
                T_ATTACH if req[16..20] != [0; 4] => S_INVAL,
                T_ATTACH => s.attach(u32_at(4), u32_at(8), u32_at(12)),
                T_DETACH => s.detach(u32_at(4), u32_at(8)),
                T_MAP => s.map(u32_at(4), u64_at(8)..=u64_at(16), u64_at(24), u32_at(32)),
                T_UNMAP => s.unmap(u32_at(4), u64_at(8)..=u64_at(16)),
                _ => s.probe(u32_at(4), props),
            }
        };
        Some(reply)
    }
}

impl State {
    /// Takes `ep` out of its domain, which ceases to exist once empty.
    fn leave(&mut self, ep: u32) {
        if let Some(d) = self.attached.remove(&ep)
            && !self.attached.values().any(|&other| other == d)
        {
            self.domains.remove(&d);
        }
    }

    /// Has `r`, the function at `ep`, reach what `ep`'s domain maps.
    fn translate(&self, ep: u32, r: &Requester) {
        match self.attached.get(&ep).and_then(|d| self.domains.get(d)) {
            Some(d) if d.bypass => r.bypass(),
            Some(d) => r.set(d.mappings.values().copied()),
            None => unattached(r, self.bypass),
        }
    }

    fn endpoints(&self, domain: u32) -> impl Iterator<Item = &Requester> {
        (self.attached.iter())
            .filter(move |&(_, &d)| d == domain)
            .filter_map(|(ep, _)| self.requesters.get(ep).map(|r| &**r))
    }

    /// 5.13.6.3
    fn attach(&mut self, domain: u32, ep: u32, flags: u32) -> u8 {
        let bypass = flags & ATTACH_F_BYPASS != 0;
        if flags & !ATTACH_F_BYPASS != 0 {
            return S_INVAL;
        }
        let Some(r) = self.requesters.get(&ep).cloned() else {
            return S_NOENT;
        };
        if self
            .domains
            .get(&domain)
            .is_some_and(|d| d.bypass != bypass)
        {
            return S_INVAL;
        }
        if self.attached.get(&ep) == Some(&domain) {
            return S_OK;
        }
        self.leave(ep);
        self.attached.insert(ep, domain);
        self.domains.entry(domain).or_insert(Domain {
            bypass,
            mappings: BTreeMap::new(),
        });
        self.translate(ep, &r);
        S_OK
    }

    /// 5.13.6.4: an endpoint with no function exists while attached.
    fn detach(&mut self, domain: u32, ep: u32) -> u8 {
        let r = self.requesters.get(&ep).cloned();
        match self.attached.get(&ep) {
            None if r.is_none() => return S_NOENT,
            Some(&d) if d == domain => {}
            _ => return S_INVAL,
        }
        self.leave(ep);
        if let Some(r) = r {
            unattached(&r, self.bypass);
        }
        S_OK
    }

    /// 5.13.6.5
    fn map(&mut self, domain: u32, virt: RangeInclusive<u64>, phys: u64, flags: u32) -> u8 {
        let Some(d) = self.domains.get(&domain) else {
            return S_NOENT;
        };
        let (start, end) = (*virt.start(), *virt.end());
        if flags & !(MAP_F_READ | MAP_F_WRITE | MAP_F_MMIO) != 0 || d.bypass || end < start {
            return S_INVAL;
        }
        if end > *INPUT.end() {
            return S_RANGE;
        }
        let len = end - start + 1;
        let aligned = [start, phys, len].iter().all(|a| a % PAGE == 0);
        if !aligned || phys.checked_add(len).is_none() {
            return S_RANGE;
        }
        let msi = start <= *self.msi.end() && *self.msi.start() <= end;
        if msi || overlapping(&d.mappings, &virt).next().is_some() {
            return S_INVAL;
        }
        if d.mappings.len() >= self.mappings_max {
            return S_NOMEM;
        }
        // What is at `phys` says whether it is a device's memory.
        let perm = match flags & !MAP_F_MMIO {
            MAP_F_READ => Permissions::Read,
            MAP_F_WRITE => Permissions::Write,
            0 => Permissions::No,
            _ => Permissions::ReadWrite,
        };
        let m = Mapping {
            iova: start,
            len,
            gpa: phys,
            perm,
        };
        if let Err(e) = self.endpoints(domain).try_for_each(|r| r.map(m)) {
            warn!("virtio-iommu: {e}");
            for r in self.endpoints(domain) {
                if let Err(e) = r.unmap(start) {
                    warn!("virtio-iommu: {e}");
                }
            }
            return S_DEVERR;
        }
        if let Some(d) = self.domains.get_mut(&domain) {
            d.mappings.insert(start, m);
        }
        S_OK
    }

    /// 5.13.6.6: every mapping within `virt`, unless that would split one.
    fn unmap(&mut self, domain: u32, virt: RangeInclusive<u64>) -> u8 {
        let Some(d) = self.domains.get(&domain) else {
            return S_NOENT;
        };
        if d.bypass || virt.end() < virt.start() {
            return S_INVAL;
        }
        let hit: Vec<Mapping> = overlapping(&d.mappings, &virt).collect();
        let split = |m: &Mapping| m.iova < *virt.start() || m.iova + (m.len - 1) > *virt.end();
        if hit.iter().any(split) {
            return S_RANGE;
        }
        for m in hit {
            // What an endpoint may still reach stays mapped, to try again.
            if let Err(e) = self.endpoints(domain).try_for_each(|r| r.unmap(m.iova)) {
                warn!("virtio-iommu: {e}");
                return S_DEVERR;
            }
            if let Some(d) = self.domains.get_mut(&domain) {
                d.mappings.remove(&m.iova);
            }
        }
        S_OK
    }

    /// 5.13.6.8: one property, that MSIs bypass translation at the local
    /// APICs' addresses.
    fn probe(&self, ep: u32, props: &mut [u8]) -> u8 {
        if props.len() != PROBE_SIZE {
            return S_INVAL;
        }
        if !self.requesters.contains_key(&ep) {
            return S_NOENT;
        }
        let msi = &mut props[..RESV_MEM_LEN];
        msi[0..2].copy_from_slice(&PROBE_T_RESV_MEM.to_le_bytes());
        msi[2..4].copy_from_slice(&(RESV_MEM_LEN as u16 - 4).to_le_bytes());
        msi[4] = RESV_MEM_T_MSI;
        msi[8..16].copy_from_slice(&self.msi.start().to_le_bytes());
        msi[16..24].copy_from_slice(&self.msi.end().to_le_bytes());
        S_OK
    }
}

/// The mappings of `mappings` that overlap `virt`.
fn overlapping<'a>(
    mappings: &'a BTreeMap<u64, Mapping>,
    virt: &RangeInclusive<u64>,
) -> impl Iterator<Item = Mapping> + 'a {
    let (start, end) = (*virt.start(), *virt.end());
    let before = mappings.range(..start).next_back().map(|(_, m)| m);
    let before = before.filter(move |m| m.iova + (m.len - 1) >= start);
    before
        .into_iter()
        .chain(mappings.range(start..=end).map(|(_, m)| m))
        .copied()
}

#[cfg(test)]
mod tests;
