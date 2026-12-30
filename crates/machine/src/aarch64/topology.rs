//! Where each vCPU sits among sockets, cores and threads, which ACPI's PPTT
//! tells the guest. There are no dies: the PPTT can only say a die is a
//! level between core and socket, which Linux takes for a cluster.

use anyhow::Result;
use vm_config::Cpus;

/// The sockets, cores and threads of an arm64 machine.
#[derive(Clone, Copy, Debug)]
pub struct Topology {
    cpus: Cpus,
}

impl crate::Topology for Topology {
    const LLC: &'static str = "socket";
    const DIES: bool = false;

    fn new(cpus: Cpus) -> Result<Self> {
        debug_assert_eq!(cpus.dies.get(), 1);
        Ok(Self { cpus })
    }

    fn count(self) -> u8 {
        self.cpus.count()
    }

    fn die(self, n: u8) -> u8 {
        n / (self.threads() * self.cores())
    }
}

impl Topology {
    pub const fn sockets(self) -> u8 {
        self.cpus.sockets.get()
    }

    /// In each socket.
    pub const fn cores(self) -> u8 {
        self.cpus.cores.get()
    }

    /// In each core.
    pub const fn threads(self) -> u8 {
        self.cpus.threads.get()
    }
}

/// vCPU `n`'s affinity in `MPIDR_EL1`: 16 CPUs in each Aff1, as many as an
/// SGI's target list has. KVM numbers its vCPUs so whatever their topology,
/// and it can tell a guest nothing the PPTT does not.
pub const fn mpidr(n: u8) -> u64 {
    (n & 0xf) as u64 | ((n >> 4) as u64) << 8
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Topology as _;

    #[test]
    fn vcpus_count_through_threads_cores_and_sockets() {
        let t = Topology::new("sockets=2,cores=3,threads=2".parse().unwrap()).unwrap();
        assert_eq!((t.count(), t.die(5), t.die(6)), (12, 0, 1));
        let ids = [0, 1, 15, 16, 254].map(mpidr);
        assert_eq!(ids, [0, 1, 0xf, 0x100, 0xf0e]);
    }
}
