//! The guest's side of an end-to-end test: checks of each class of device,
//! told what the device should present, which the chips and the VMM's own
//! devices share, and what a check is made of, for checks of other devices.
//! Each check prints `e2e_protocol` lines.

#![cfg(target_os = "linux")]

pub mod bench;
pub mod check;
pub mod clock;
pub mod disk;
pub mod mem;
pub mod nested;
pub mod nvidia;
pub mod nvme;
pub mod pci;
pub mod power_button;
pub mod reboot;
pub mod sys;
pub mod tap;
pub mod topology;
pub mod virtio_blk;
pub mod virtio_net;
pub mod vsock;
