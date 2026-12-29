//! What runs the guest: KVM on Linux, Hypervisor.framework on macOS. Each
//! one's `Vm` has the same methods, and one is compiled in.

#[cfg(target_os = "macos")]
mod hvf;
#[cfg(target_os = "linux")]
mod kvm;

#[cfg(target_os = "macos")]
pub(crate) use hvf::{Statistics, Vm, check_host};
#[cfg(target_os = "linux")]
pub(crate) use kvm::{Statistics, Vm, check_host};

use crate::vcpu_exits::Device;
use anyhow::Result;
use log::{debug, warn};
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use vm_device::bus::MmioAddress;
use vm_device::device_manager::{IoManager, MmioManager};

/// Why the VM stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Exit {
    Shutdown,
    Reset,
    /// By the user: a signal, or Ctrl-A x.
    Stopped,
}

/// What stops the VM: whatever sends first.
pub(crate) type Exits = (Sender<Result<Exit>>, Receiver<Result<Exit>>);

/// The exit to act on of `exit` and those `rx` has since, once the vCPUs
/// have stopped: others may have reset too, but a failure or the user goes
/// first.
fn foremost(mut exit: Result<Exit>, rx: &Receiver<Result<Exit>>) -> Result<Exit> {
    while matches!(exit, Ok(Exit::Reset))
        && let Ok(other) = rx.try_recv()
    {
        exit = other;
    }
    exit
}

/// Failures of one kind, which a guest can cause as often as it likes: the
/// first is a warning, and the rest are not to fill the host's log.
#[derive(Debug, Default)]
struct Failures(AtomicBool);

impl Failures {
    fn log(&self, failure: fmt::Arguments<'_>) {
        if self.first() {
            warn!("{failure}; any more are for the debug log");
        } else {
            debug!("{failure}");
        }
    }

    fn first(&self) -> bool {
        !self.0.swap(true, Ordering::Relaxed)
    }
}

/// A vCPU's read of `addr`, all ones if there is no device.
fn mmio_read(io: &IoManager, addr: u64, data: &mut [u8]) -> Device {
    let claimed = io.mmio_read(MmioAddress(addr), data).is_ok();
    if !claimed {
        data.fill(0xff);
    }
    Device::at_address(addr, claimed)
}

/// A vCPU's write to `addr`.
fn mmio_write(io: &IoManager, addr: u64, data: &[u8]) -> Device {
    let claimed = io.mmio_write(MmioAddress(addr), data).is_ok();
    if !claimed {
        debug!("unhandled write {addr:#x} {data:x?}");
    }
    Device::at_address(addr, claimed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_failure_of_a_kind_is_a_warning() {
        let (msis, doorbells) = (Failures::default(), Failures::default());
        assert!(msis.first());
        assert!(!msis.first());
        assert!(doorbells.first());
    }
}
