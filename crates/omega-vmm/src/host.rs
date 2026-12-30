//! What a host, and the machines of its architecture, can do for a VM, and
//! what is refused of one for the lack of it: as it starts, and for a device
//! plugged into it. docs/platforms.md has it as a table.
//!
//! What takes asking the hypervisor is not here, such as whether guests can
//! nest, nor what depends on a file or a device.

use anyhow::{Result, ensure};
use hypervisor::Arch;
use machine::Topology as _;
use seccomp::Seccomp;
use vm_config::Wire;

pub(crate) const NO_VFIO: &str = "VFIO, vfio-user and virtio-fs devices need Linux";

/// What a host can do for a VM.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Features {
    /// VFIO, vfio-user and vhost-user devices, for which alone RAM can be
    /// shared.
    vfio: bool,
    taps: bool,
    seccomp: bool,
    /// The most queues a disk has unless more are asked for.
    pub disk_queues: u8,
    machines: Machines,
}

/// What the machines of an architecture can have.
#[derive(Clone, Copy, Debug)]
struct Machines {
    vtd: bool,
    dies: bool,
}

impl Machines {
    const fn of<A: machine::Arch>() -> Self {
        Self {
            vtd: A::MAP.vtd.is_some(),
            dies: A::Topology::DIES,
        }
    }
}

/// The one that omega-vmm runs on.
pub(crate) const HERE: Features = if cfg!(target_os = "macos") {
    Features::macos::<Arch>()
} else {
    Features::linux::<Arch>()
};

impl Features {
    pub(crate) const fn linux<A: machine::Arch>() -> Self {
        Self {
            vfio: true,
            taps: true,
            seccomp: true,
            // Each has a thread and descriptors of its own.
            disk_queues: 16,
            machines: Machines::of::<A>(),
        }
    }

    pub(crate) const fn macos<A: machine::Arch>() -> Self {
        Self {
            vfio: false,
            taps: false,
            seccomp: false,
            // Each has 4 threads, and a guest of 10 vCPUs, each reading 4 KiB
            // at a time, gets the most from 2.
            disk_queues: 2,
            machines: Machines::of::<A>(),
        }
    }

    /// Refuses `dev` if it, or a device below it, cannot be on this host.
    pub(crate) fn check(self, dev: &vm_config::Device) -> Result<()> {
        ensure!(self.vfio || !dev.maps_memory(), "{dev}: {NO_VFIO}");
        ensure!(
            self.taps || !on_tap(dev),
            "macOS has no taps: give a network device a socket"
        );
        Ok(())
    }
}

/// Refuses `vm` if it cannot be on `host` as it is described.
pub(crate) fn validate(vm: &vm_config::Vm, seccomp: Seccomp, host: Features) -> Result<()> {
    ensure!(
        host.machines.vtd || vm.iommu != vm_config::Iommu::Intel,
        "--iommu intel is for x86-64 guests; use --iommu virtio"
    );
    ensure!(
        host.seccomp || seccomp == Seccomp::Off,
        "--seccomp: macOS has no system call filters"
    );
    ensure!(host.vfio || !vm.shared_memory, "--shared-memory: {NO_VFIO}");
    for dev in &vm.pci {
        host.check(dev)?;
    }
    ensure!(
        host.machines.dies || vm.cpus.dies.get() == 1,
        "{}: an arm64 guest cannot be told of dies; use sockets=N",
        vm.cpus
    );
    Ok(())
}

/// Whether `dev` or a device below it is a network device on a tap.
fn on_tap(dev: &vm_config::Device) -> bool {
    matches!(dev, vm_config::Device::Net(n) if matches!(n.wire, Wire::Tap(_)))
        || (dev.ports().iter()).any(|(_, d)| d.is_some_and(on_tap))
}

#[cfg(test)]
mod tests {
    use super::*;
    use machine::{Aarch64, X86_64};
    use serde_json::{Value, json};

    const HOSTS: [Features; 3] = [
        Features::linux::<X86_64>(),
        Features::linux::<Aarch64>(),
        Features::macos::<Aarch64>(),
    ];

    /// What each of `HOSTS` says of a VM that is `asked` for beside a kernel;
    /// None if it can be.
    fn said(asked: &Value, seccomp: Seccomp) -> [Option<String>; 3] {
        let mut vm = json!({"kernel": "bzImage"});
        for (key, value) in asked.as_object().unwrap() {
            vm[key] = value.clone();
        }
        let vm = serde_json::from_value(vm).unwrap();
        HOSTS.map(|host| {
            let refused = validate(&vm, seccomp, host).err();
            refused.map(|e| format!("{e:#}"))
        })
    }

    #[test]
    fn what_each_host_lacks() {
        const INTEL: &str = "--iommu intel is for x86-64 guests; use --iommu virtio";
        const DIES: &str = "dies=2,cores=2: \
                            an arm64 guest cannot be told of dies; use sockets=N";
        const SHARED: &str = "--shared-memory: VFIO, vfio-user and virtio-fs devices need Linux";
        let refused = |why: [Option<&str>; 3]| why.map(|w| w.map(str::to_owned));
        let say = |asked| said(&asked, Seccomp::Off);

        assert_eq!(say(json!({})), refused([None; 3]));
        let intel = json!({"iommu": "intel"});
        assert_eq!(say(intel), refused([None, Some(INTEL), Some(INTEL)]));
        let dies = json!({"cpus": "dies=2,cores=2"});
        assert_eq!(say(dies), refused([None, Some(DIES), Some(DIES)]));
        let shared = json!({"shared_memory": true});
        assert_eq!(say(shared), refused([None, None, Some(SHARED)]));
        for seccomp in [Seccomp::On, Seccomp::Log] {
            let why = Some("--seccomp: macOS has no system call filters");
            assert_eq!(said(&json!({}), seccomp), refused([None, None, why]));
        }
    }

    #[test]
    fn devices_wherever_they_are() {
        const TAP: &str = "macOS has no taps: give a network device a socket";
        let vfio = json!({"type": "vfio", "device": "0000:01:00.0"});
        let user = json!({"type": "vfio_user", "socket": "/a.sock"});
        let fs = json!({"type": "fs", "socket": "/a.sock", "tag": "share"});
        let tap = json!({"type": "net", "tap": "tap0"});
        let socket = json!({"type": "net", "socket": "/a.sock"});
        for (device, why) in [
            (vfio, Some(format!("VFIO 0000:01:00.0: {NO_VFIO}"))),
            (user, Some(format!("vfio-user /a.sock: {NO_VFIO}"))),
            (fs, Some(format!("fs share on /a.sock: {NO_VFIO}"))),
            (tap, Some(TAP.to_owned())),
            (socket, None),
        ] {
            let alone = said(&json!({"pci": [device]}), Seccomp::Off);
            assert_eq!(alone, [None, None, why.clone()]);
            let switch = json!({"type": "switch", "id": "sw0", "ports": [null, device]});
            let port = json!({"type": "root_port", "id": "rp0", "device": switch});
            let below = said(&json!({"pci": [port]}), Seccomp::Off);
            // Of the outermost, but for a tap, of which there is one kind.
            let why = why.map(|why| match why.split_once(": ") {
                Some((_, NO_VFIO)) => format!("root port rp0: {NO_VFIO}"),
                _ => why,
            });
            assert_eq!(below, [None, None, why]);
        }
    }
}
