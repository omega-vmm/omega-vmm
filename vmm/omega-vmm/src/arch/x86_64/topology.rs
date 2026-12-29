//! Where each vCPU sits among sockets, dies, cores and threads, and the
//! CPUID leaves that tell the guest so.
//!
//! An APIC ID packs the thread, core, die and socket into fields as wide as
//! their counts need, as hardware does; each vCPU's KVM ID is its APIC ID.
//! The guest reads the field widths from leaf 0x1f (or 0xb) on any vendor,
//! and from 0x80000008 and 0x8000001e on AMD. A core's threads share its
//! L1 and L2, a die's cores its L3 (leaves 4 and 0x8000001d).

use anyhow::{Result, ensure};
use vmm_api::config::Cpus;

/// Leaf 0x1f and 0xb level types.
const SMT: u32 = 1;
const CORE: u32 = 2;
const DIE: u32 = 5;
const HTT: u32 = 1 << 28;

/// What has a last-level cache of its own, as `Topology::die` counts them.
pub(crate) const LLC: &str = "die";

/// What CPUID gives for `function` in EAX and `index` in ECX.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Leaf {
    pub function: u32,
    pub index: u32,
    pub eax: u32,
    pub ebx: u32,
    pub ecx: u32,
    pub edx: u32,
}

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

    /// How many vCPUs a socket has.
    fn in_package(&self) -> u32 {
        let c = self.cpus;
        [c.threads, c.cores, c.dies]
            .map(|n| u32::from(n.get()))
            .iter()
            .product()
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

    /// Makes `leaf`, one of the host's, describe vCPU `n` in this topology,
    /// beside `levels`.
    pub(crate) fn describe(&self, leaf: &mut Leaf, n: u8) {
        let apic = u32::from(self.apic_id(n));
        let c = self.cpus;
        let (threads, dies) = (u32::from(c.threads.get()), u32::from(c.dies.get()));
        let field = |bits: u32| (1_u32 << bits) - 1;
        // How many APIC IDs share a cache, less one, by its level.
        let sharing = |level| {
            field(if level <= 2 {
                self.thread_bits
            } else {
                self.core_shift()
            })
        };
        match leaf.function {
            0 => leaf.eax = leaf.eax.max(0x1f),
            1 => {
                let ids = field(self.package_shift()).min(0xfe) + 1;
                leaf.ebx = leaf.ebx & 0xffff | ids << 16 | apic << 24;
                leaf.edx |= HTT;
            }
            4 if leaf.eax & 0x1f != 0 => {
                let cores = field(self.core_bits + self.die_bits).min(0x3f);
                leaf.eax = leaf.eax & 0x3fff | sharing(leaf.eax >> 5 & 7) << 14 | cores << 26;
            }
            0x8000_0008 => {
                leaf.ecx =
                    leaf.ecx & !0xf0ff | self.package_shift() << 12 | (self.in_package() - 1);
            }
            0x8000_001d if leaf.eax & 0x1f != 0 => {
                leaf.eax = leaf.eax & !(0xfff << 14) | sharing(leaf.eax >> 5 & 7) << 14;
            }
            0x8000_001e => {
                leaf.eax = apic;
                leaf.ebx =
                    leaf.ebx & !0xffff | (apic >> self.thread_bits & 0xff) | (threads - 1) << 8;
                let die = apic >> self.core_shift() & 0xff;
                leaf.ecx = leaf.ecx & !0x7ff | die | (dies - 1).min(7) << 8;
            }
            _ => {}
        }
    }

    /// Leaves 0x1f and 0xb for vCPU `n`, in place of all that the host has
    /// of them: how wide the APIC ID's fields are, by index.
    pub(crate) fn levels(&self, n: u8) -> Vec<Leaf> {
        let in_core = u32::from(self.cpus.threads.get());
        let in_die = in_core * u32::from(self.cpus.cores.get());
        let levels_1f = [
            (SMT, self.thread_bits, in_core),
            (CORE, self.core_shift(), in_die),
            (DIE, self.package_shift(), self.in_package()),
            (0, 0, 0),
        ];
        let levels_b = [
            (SMT, self.thread_bits, in_core),
            (CORE, self.package_shift(), self.in_package()),
            (0, 0, 0),
        ];
        let leaf = |function, index, (kind, shift, count): (u32, u32, u32)| Leaf {
            function,
            index,
            eax: shift,
            ebx: count,
            ecx: kind << 8 | index,
            edx: self.apic_id(n).into(),
        };
        let leaves = (0..).zip(levels_1f).map(|(i, l)| leaf(0x1f, i, l));
        leaves
            .chain((0..).zip(levels_b).map(|(i, l)| leaf(0xb, i, l)))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn topology(s: &str) -> Topology {
        Topology::new(s.parse().unwrap()).unwrap()
    }

    fn leaf(function: u32, index: u32, eax: u32) -> Leaf {
        Leaf {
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
        let mut cpuid = [
            leaf(0, 0, 0x10),
            leaf(1, 0, 0),
            leaf(4, 0, l1),
            leaf(4, 1, l3),
            leaf(4, 2, 0),
            leaf(0x8000_0008, 0, 0),
            leaf(0x8000_001d, 0, l3),
            leaf(0x8000_001e, 0, 0),
        ];
        // vCPU 23: thread 1 of core 2 of die 1 of socket 1.
        for leaf in &mut cpuid {
            t.describe(leaf, 23);
        }
        let cpuid = [&cpuid[..], &t.levels(23)].concat();
        let apic = 1 << 4 | 1 << 3 | 2 << 1 | 1;
        assert_eq!(t.apic_id(23), apic);
        let get = |f: u32, i: u32| {
            *cpuid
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
    }
}
