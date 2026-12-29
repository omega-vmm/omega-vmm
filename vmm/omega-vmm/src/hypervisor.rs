//! What runs the guest: KVM on Linux, Hypervisor.framework on macOS. Each is
//! a `Vm` with a `Vcpu`, and one is compiled in; `run` has the vCPUs'
//! threads for both.

#[cfg(target_os = "macos")]
mod hvf;
#[cfg(target_os = "linux")]
mod kvm;
mod run;

#[cfg(target_os = "macos")]
pub(crate) use hvf::Vm as Hypervisor;
#[cfg(target_os = "linux")]
pub(crate) use kvm::Vm as Hypervisor;

use crate::devices::line::Line;
use crate::metrics::{Metrics, Statistics};
use crate::vcpu_exits::{Access, Device};
use anyhow::{Result, ensure};
use log::{debug, warn};
use std::fmt;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::thread::JoinHandle;
use vm_device::bus::MmioAddress;
use vm_device::device_manager::{IoManager, MmioManager};
use vm_memory::GuestMemoryMmap;
use vmm_api::config;
use vmm_machine::{Exit, mmio64};
use vmm_pci::{IoEvents, Irq};
use vmm_seccomp::Seccomp;

/// The architecture of the guests that the hypervisor runs.
pub(crate) type Arch = <Hypervisor as Vm>::Arch;
type Topology<V> = <<V as Vm>::Arch as vmm_machine::Arch>::Topology;
type Firmware<V> = <<V as Vm>::Arch as vmm_machine::Arch>::Firmware;

/// What stops the VM: whatever sends first.
pub(crate) type Exits = (Sender<Result<Exit>>, Receiver<Result<Exit>>);

/// A VM, its interrupt controller and its memory.
pub(crate) trait Vm: Sized {
    type Arch: vmm_machine::Arch;
    type Vcpu: Vcpu;

    /// Refuses what this host cannot do for `vm`, if it can say so before it
    /// is asked.
    fn check_host(_vm: &config::Vm, _seccomp: Seccomp) -> Result<()> {
        Ok(())
    }

    /// With `size` bytes of RAM, `shared` if a device's `dma::Mapper` is to
    /// map it. With `nested` the guest can run guests of its own; without a
    /// say, that is up to the hypervisor.
    fn new(size: u64, shared: bool, nested: Option<bool>, topology: Topology<Self>)
    -> Result<Self>;

    fn memory(&self) -> &Memory;

    /// How firmware describes the VM, where that is the hypervisor's to say.
    fn firmware(&self) -> Firmware<Self>;

    /// Delivers MSIs.
    fn irq(&self) -> Irq;

    /// Interrupt `irq`, for a device to raise.
    fn line(&self, irq: u32) -> Result<Line>;

    /// Doorbells, which a vCPU's write of any width signals before any lock
    /// of the devices.
    fn io_events(&self) -> IoEvents;

    /// Has `io` reach what devices the hypervisor leaves to the VMM.
    fn register(&self, _io: &mut IoManager) -> Result<()> {
        Ok(())
    }

    /// What makes each vCPU, once for each start of the VM. vCPU 0, the boot
    /// CPU, starts at `entry`.
    fn vcpus(&self, entry: u64) -> Result<Vec<Seed<Self>>>;

    /// Those of the VM and the vCPUs that are to be of `seeds`.
    fn statistics(&self, _seeds: &[Seed<Self>]) -> Vec<Box<dyn Statistics>> {
        Vec::new()
    }

    /// Runs the vCPUs until one fails or something sends on `exits`, and
    /// stops them. The boot CPU starts at `entry`.
    fn run(
        &self,
        entry: u64,
        io: &Arc<IoManager>,
        exits: &Exits,
        seccomp: Seccomp,
        metrics: Option<&Metrics>,
    ) -> Result<Exit> {
        let seeds = self.vcpus(entry)?;
        let statistics = metrics.map_or_else(Vec::new, |_| self.statistics(&seeds));
        run::run::<Self::Vcpu>(seeds, io, exits, seccomp, metrics, statistics)
    }

    /// Resets all but the RAM, once the vCPUs have stopped and the devices
    /// are reset, which takes their doorbells away.
    fn reset(&self) -> Result<()>;
}

type Seed<V> = <<V as Vm>::Vcpu as Vcpu>::Seed;

/// A vCPU, which only the thread that made it uses.
pub(crate) trait Vcpu: Sized {
    /// What the thread makes it of.
    type Seed: Send + 'static;
    /// What `kick` needs of it.
    type Kicker: Send + 'static;

    fn new(seed: Self::Seed) -> Result<Self>;

    fn kicker(&self) -> Self::Kicker;

    /// Runs the guest until it exits, if only for a kick; calls `exited`, and
    /// then does what the exit is for, which may be an access to `io`.
    fn run(&mut self, io: &IoManager, exited: impl FnOnce()) -> Result<Ran>;

    /// Has `run` return on `thread`, the vCPU's, as the VM stops. It may be
    /// lost on one that is yet to enter the guest.
    fn kick(kicker: &Self::Kicker, thread: &JoinHandle<()>);
}

/// What came of running a vCPU.
#[derive(Debug)]
pub(crate) enum Ran {
    /// An access to a device, or to none.
    Access(Device, Access),
    Nothing,
    Stop(Exit),
}

/// The guest's RAM, and the window of 64-bit MMIO above it.
#[derive(Debug)]
pub(crate) struct Memory {
    pub ram: GuestMemoryMmap,
    pub mmio64: Range<u64>,
}

impl Memory {
    /// `size` bytes, `shared` as in `Vm::new`, where the guest's physical
    /// addresses have `bits`.
    fn new<A: vmm_machine::Arch>(size: u64, shared: bool, bits: u32) -> Result<Self> {
        let mmio64 = mmio64(bits);
        let ram = A::ram(size);
        ensure!(
            ram.iter().all(|r| r.end <= mmio64.start),
            "the VM's memory does not fit below its devices', at {} GiB",
            mmio64.start >> 30
        );
        let ram = if shared {
            guest_ram::shared(&ram)?
        } else {
            guest_ram::private(&ram)?
        };
        Ok(Self { ram, mmio64 })
    }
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
