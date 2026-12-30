//! Tests that boot guests, a module for each thing tested.

mod aer;
mod agent;
mod clock;
mod disk;
mod guest_lost;
mod hotplug;
mod metrics;
mod nested;
mod net;
mod pcie;
mod power;
#[cfg(not(all(target_arch = "x86_64", target_os = "linux")))]
mod refused;
mod rng;
#[cfg(target_os = "linux")]
mod seccomp;
mod topology;
mod ubuntu;
mod vsock;
