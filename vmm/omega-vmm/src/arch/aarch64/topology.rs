//! Where each vCPU sits among sockets, cores and threads, which ACPI's PPTT
//! tells the guest. There are no dies: the PPTT can only say a die is a
//! level between core and socket, which Linux takes for a cluster.

use anyhow::{Result, ensure};
use vmm_api::config::Cpus;

/// What has a last-level cache of its own, as `Topology::die` counts them.
pub(crate) const LLC: &str = "socket";

#[derive(Clone, Copy, Debug)]
pub(crate) struct Topology {
    cpus: Cpus,
}

impl Topology {
    pub(crate) fn new(cpus: Cpus) -> Result<Self> {
        ensure!(
            cpus.dies.get() == 1,
            "{cpus}: an arm64 guest cannot be told of dies; use sockets=N"
        );
        Ok(Self { cpus })
    }

    pub(crate) fn count(self) -> u8 {
        self.cpus.count()
    }

    pub(crate) const fn sockets(self) -> u8 {
        self.cpus.sockets.get()
    }

    /// In each socket.
    pub(crate) const fn cores(self) -> u8 {
        self.cpus.cores.get()
    }

    /// In each core.
    pub(crate) const fn threads(self) -> u8 {
        self.cpus.threads.get()
    }

    /// The socket vCPU `n` is on.
    pub(crate) const fn die(self, n: u8) -> u8 {
        n / (self.threads() * self.cores())
    }
}

/// vCPU `n`'s affinity in `MPIDR_EL1`: 16 CPUs in each Aff1, as many as an
/// SGI's target list has. KVM numbers its vCPUs so whatever their topology,
/// and it can tell a guest nothing the PPTT does not.
pub(crate) const fn mpidr(n: u8) -> u64 {
    (n & 0xf) as u64 | ((n >> 4) as u64) << 8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vcpus_count_through_threads_cores_and_sockets() {
        let t = Topology::new("sockets=2,cores=3,threads=2".parse().unwrap()).unwrap();
        assert_eq!((t.count(), t.die(5), t.die(6)), (12, 0, 1));
        let ids = [0, 1, 15, 16, 254].map(mpidr);
        assert_eq!(ids, [0, 1, 0xf, 0x100, 0xf0e]);
    }

    #[test]
    fn dies_are_refused() {
        let e = Topology::new("dies=2,cores=2".parse().unwrap()).unwrap_err();
        assert!(e.to_string().contains("use sockets=N"), "{e}");
    }
}
