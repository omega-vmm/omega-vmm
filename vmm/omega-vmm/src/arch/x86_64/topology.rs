//! Where each vCPU sits among sockets, dies, cores and threads, and the
//! CPUID leaves that tell the guest so.
//!
//! An APIC ID packs the thread, core, die and socket into fields as wide as
//! their counts need, as hardware does; each vCPU's KVM ID is its APIC ID.
//! The guest reads the field widths from leaf 0x1f (or 0xb) on any vendor,
//! and from 0x80000008 and 0x8000001e on AMD. A core's threads share its
//! L1 and L2, a die's cores its L3 (leaves 4 and 0x8000001d).

use anyhow::{Result, ensure};
use kvm_bindings::{CpuId, KVM_CPUID_FLAG_SIGNIFCANT_INDEX, kvm_cpuid_entry2};
use vmm_api::config::Cpus;

/// Leaf 0x1f and 0xb level types.
const SMT: u32 = 1;
const CORE: u32 = 2;
const DIE: u32 = 5;
const HTT: u32 = 1 << 28;

/// What has a last-level cache of its own, as `Topology::die` counts them.
pub(crate) const LLC: &str = "die";

#[derive(Clone, Copy, Debug)]
pub(crate) struct Topology {
    cpus: Cpus,
    thread_bits: u32,
    core_bits: u32,
    die_bits: u32,
}

/// The bits that number `n` things.
const fn bits(n: u8) -> u32 {
    u8::BITS - (n - 1).leading_zeros()
}

impl Topology {
    pub(crate) fn new(cpus: Cpus) -> Result<Self> {
        let t = Self {
            cpus,
            thread_bits: bits(cpus.threads.get()),
            core_bits: bits(cpus.cores.get()),
            die_bits: bits(cpus.dies.get()),
        };
        ensure!(
            t.wide_apic_id(cpus.count() - 1) < 0xff,
            "{cpus}: APIC IDs, with each level rounded up to a power of 2, go past 254"
        );
        Ok(t)
    }

    pub(crate) fn count(&self) -> u8 {
        self.cpus.count()
    }

    const fn core_shift(&self) -> u32 {
        self.thread_bits + self.core_bits
    }

    const fn package_shift(&self) -> u32 {
        self.core_shift() + self.die_bits
    }

    /// The die vCPU `n` is on, counting across sockets.
    pub(crate) const fn die(&self, n: u8) -> u8 {
        n / (self.cpus.threads.get() * self.cpus.cores.get())
    }

    /// vCPU `n`'s APIC ID.
    pub(crate) fn apic_id(&self, n: u8) -> u8 {
        // `new` makes sure it fits.
        self.wide_apic_id(n) as u8
    }

    fn wide_apic_id(&self, n: u8) -> u32 {
        let c = self.cpus;
        let thread = n % c.threads;
        let n = n / c.threads;
        let core = n % c.cores;
        let n = n / c.cores;
        let (die, socket) = (n % c.dies, n / c.dies);
        u32::from(socket) << self.package_shift()
            | u32::from(die) << self.core_shift()
            | u32::from(core) << self.thread_bits
            | u32::from(thread)
    }

    /// Makes the host's CPUID describe vCPU `n` in this topology.
    pub(crate) fn set_cpuid(&self, cpuid: &mut CpuId, n: u8) -> Result<()> {
        let apic = u32::from(self.apic_id(n));
        let c = self.cpus;
        let (threads, cores, dies) = (c.threads.get(), c.cores.get(), c.dies.get());
        let in_core = u32::from(threads);
        let in_die = in_core * u32::from(cores);
        let in_package = in_die * u32::from(dies);
        let field = |bits: u32| (1_u32 << bits) - 1;
        // How many APIC IDs share a cache, less one, by its level.
        let sharing = |level| {
            field(if level <= 2 {
                self.thread_bits
            } else {
                self.core_shift()
            })
        };

        cpuid.retain(|e| e.function != 0xb && e.function != 0x1f);
        for e in cpuid.as_mut_slice() {
            match e.function {
                0 => e.eax = e.eax.max(0x1f),
                1 => {
                    let ids = field(self.package_shift()).min(0xfe) + 1;
                    e.ebx = e.ebx & 0xffff | ids << 16 | apic << 24;
                    e.edx |= HTT;
                }
                4 if e.eax & 0x1f != 0 => {
                    let cores = field(self.core_bits + self.die_bits).min(0x3f);
                    e.eax = e.eax & 0x3fff | sharing(e.eax >> 5 & 7) << 14 | cores << 26;
                }
                0x8000_0008 => {
                    e.ecx = e.ecx & !0xf0ff | self.package_shift() << 12 | (in_package - 1);
                }
                0x8000_001d if e.eax & 0x1f != 0 => {
                    e.eax = e.eax & !(0xfff << 14) | sharing(e.eax >> 5 & 7) << 14;
                }
                0x8000_001e => {
                    e.eax = apic;
                    e.ebx =
                        e.ebx & !0xffff | (apic >> self.thread_bits & 0xff) | (in_core - 1) << 8;
                    let die = apic >> self.core_shift() & 0xff;
                    e.ecx = e.ecx & !0x7ff | die | (u32::from(dies) - 1).min(7) << 8;
                }
                _ => {}
            }
        }
        let leaf = |function, index, (kind, shift, count): (u32, u32, u32)| kvm_cpuid_entry2 {
            function,
            index,
            flags: KVM_CPUID_FLAG_SIGNIFCANT_INDEX,
            eax: shift,
            ebx: count,
            ecx: kind << 8 | index,
            edx: apic,
            ..Default::default()
        };
        let levels_1f = [
            (SMT, self.thread_bits, in_core),
            (CORE, self.core_shift(), in_die),
            (DIE, self.package_shift(), in_package),
            (0, 0, 0),
        ];
        let levels_b = [
            (SMT, self.thread_bits, in_core),
            (CORE, self.package_shift(), in_package),
            (0, 0, 0),
        ];
        let leaves = (0..).zip(levels_1f).map(|(i, l)| leaf(0x1f, i, l));
        for e in leaves.chain((0..).zip(levels_b).map(|(i, l)| leaf(0xb, i, l))) {
            cpuid.push(e)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn topology(s: &str) -> Topology {
        Topology::new(s.parse().unwrap()).unwrap()
    }

    fn entry(function: u32, index: u32, eax: u32) -> kvm_cpuid_entry2 {
        kvm_cpuid_entry2 {
            function,
            index,
            eax,
            ..Default::default()
        }
    }

    #[test]
    fn apic_ids_pack_each_level() {
        let t = topology("sockets=2,cores=3,threads=2");
        let ids: Vec<u8> = (0..t.count()).map(|n| t.apic_id(n)).collect();
        // Thread in bit 0, core in bits 1 and 2, socket from bit 3.
        assert_eq!(ids, [0, 1, 2, 3, 4, 5, 8, 9, 10, 11, 12, 13]);
        let t = topology("sockets=2,dies=2,cores=2");
        let ids: Vec<u8> = (0..t.count()).map(|n| t.apic_id(n)).collect();
        assert_eq!(ids, [0, 1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(topology("5").apic_id(4), 4);
        assert_eq!(t.die(5), 2);
    }

    #[test]
    fn apic_ids_stop_at_254() {
        assert!(Topology::new("sockets=2,cores=127".parse().unwrap()).is_ok());
        assert!(Topology::new("sockets=3,cores=65".parse().unwrap()).is_err());
        assert!(Topology::new("255".parse().unwrap()).is_ok());
        assert!(Topology::new("cores=65,threads=3".parse().unwrap()).is_err());
    }

    #[test]
    fn cpuid_describes_the_topology() {
        let t = topology("sockets=2,dies=2,cores=3,threads=2");
        let l1 = 1 << 5 | 1;
        let l3 = 3 << 5 | 3;
        let mut cpuid = CpuId::from_entries(&[
            entry(0, 0, 0x10),
            entry(1, 0, 0),
            entry(4, 0, l1),
            entry(4, 1, l3),
            entry(4, 2, 0),
            entry(0xb, 0, 7),
            entry(0x8000_0008, 0, 0),
            entry(0x8000_001d, 0, l3),
            entry(0x8000_001e, 0, 0),
        ])
        .unwrap();
        // vCPU 23: thread 1 of core 2 of die 1 of socket 1.
        t.set_cpuid(&mut cpuid, 23).unwrap();
        let apic = 1 << 4 | 1 << 3 | 2 << 1 | 1;
        assert_eq!(t.apic_id(23), apic);
        let get = |f: u32, i: u32| {
            *cpuid
                .as_slice()
                .iter()
                .find(|e| e.function == f && e.index == i)
                .unwrap()
        };
        assert_eq!(get(0, 0).eax, 0x1f);
        assert_eq!(get(1, 0).ebx, u32::from(apic) << 24 | 16 << 16);
        assert_eq!(
            get(4, 0).eax >> 14,
            1 | 7 << 12,
            "a core's 2 threads, 8 core IDs"
        );
        assert_eq!(get(4, 1).eax >> 14 & 0xfff, 7, "a die's 8 thread IDs");
        assert_eq!(get(0x8000_0008, 0).ecx, 4 << 12 | 0xb);
        assert_eq!(get(0x8000_001d, 0).eax >> 14, 7);
        let ext = get(0x8000_001e, 0);
        assert_eq!(
            (ext.eax, ext.ebx, ext.ecx),
            (u32::from(apic), 1 << 8 | 0xe, 1 << 8 | 3)
        );
        let level = |f, i| {
            let e = get(f, i);
            (e.eax, e.ebx, e.ecx, e.edx)
        };
        let a = u32::from(apic);
        assert_eq!(level(0x1f, 0), (1, 2, 1 << 8, a));
        assert_eq!(level(0x1f, 1), (3, 6, 2 << 8 | 1, a));
        assert_eq!(level(0x1f, 2), (4, 12, 5 << 8 | 2, a));
        assert_eq!(level(0x1f, 3), (0, 0, 3, a));
        assert_eq!(level(0xb, 1), (4, 12, 2 << 8 | 1, a));
        assert_eq!(level(0xb, 2), (0, 0, 2, a));
        let leaves_b = cpuid.as_slice().iter().filter(|e| e.function == 0xb);
        assert_eq!(leaves_b.count(), 3, "the host's are replaced");
    }
}
