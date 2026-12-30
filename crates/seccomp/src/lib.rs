//! The system calls each of the VMM's threads may make, as seccomp filters.
//! They are Linux's: on macOS, [`Seccomp::Off`] is the default, and the rest
//! fail.
//!
//! A thread starts with the filters of the one that spawned it, and its own
//! only narrow them: [`Thread::Vmm`] allows what any thread needs, and
//! [`Thread::Vcpu`], whose writes to a device start its workers, what any
//! worker needs.
//!
//! `io_uring` operations pass no filter, so only [`Thread::Vmm`] may set up
//! a ring, and must restrict it to the operations its worker needs.

#![deny(missing_docs)]

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;

/// Whether a thread is held to its filter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum Seccomp {
    /// The kernel kills the VMM at a system call not allowed, and logs it.
    #[cfg_attr(target_os = "linux", default)]
    On,
    /// The kernel logs a system call not allowed.
    Log,
    /// No filters.
    #[cfg_attr(target_os = "macos", default)]
    Off,
}

/// A thread, by its work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Thread {
    /// Any that sets up devices, or that has no filter of its own.
    Vmm,
    /// A vCPU.
    Vcpu,
    /// A virtio-blk queue.
    Blk,
    /// The virtio console.
    Console,
    /// The virtio-iommu, which maps DMA for devices bound to vfio-pci or
    /// over vfio-user.
    Iommu,
    /// virtio-mem, which maps memory for the vCPUs, and DMA as `Iommu` does.
    Mem,
    /// A virtio-net queue pair on a tap.
    Net,
    /// A virtio-net queue pair on a Unix datagram socket.
    NetSocket,
    /// The virtio-net control queue.
    NetCtrl,
    /// virtio-rng.
    Rng,
    /// A device served over vhost-user.
    VhostUser,
    /// virtio-vsock.
    Vsock,
}
