use crate::vcpu_exits::Access;
use anyhow::Result;
use machine::{Bus, StopReason, Target};
use std::thread::JoinHandle;

/// A vCPU, which only the thread that made it uses.
pub(crate) trait Vcpu: Sized {
    /// What the thread makes it of.
    type Seed: Send + 'static;
    /// What `kick` needs of it.
    type Kicker: Send + 'static;

    fn new(seed: Self::Seed) -> Result<Self>;

    fn kicker(&self) -> Self::Kicker;

    /// Runs the guest until it exits, if only for a kick; calls `exited`, and
    /// then does what the exit is for, which may be an access to `bus`.
    fn run(&mut self, bus: &Bus, exited: impl FnOnce()) -> Result<Exit>;

    /// Has `run` return on `thread`, the vCPU's, as the VM stops. It may be
    /// lost on one that is yet to enter the guest.
    fn kick(kicker: &Self::Kicker, thread: &JoinHandle<()>);
}

/// Why a vCPU left the guest, once that is dealt with.
#[derive(Debug)]
pub(crate) enum Exit {
    /// An access to a device, or to none.
    Access(Target, Access),
    Nothing,
    Stop(StopReason),
}
