//! Tests that boot guests, a module for each thing tested.

mod clock;
mod guest_lost;
mod hotplug;
mod metrics;
mod pcie;
mod power;
#[cfg(not(all(target_arch = "x86_64", target_os = "linux")))]
mod refused;
mod topology;
