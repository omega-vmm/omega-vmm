//! The tests every virtio device passes, the chips' and the VMM's alike.
//!
//! `transport` and `ring` hold what any device on the PCI transport owes,
//! `blk` and `net` what each type does. Each names the section of virtio
//! 1.4 (cs01) it checks; `platform` has what this project asks beyond it.

pub mod blk;
pub mod net;
pub mod platform;
pub mod ring;
pub mod transport;

use crate::driver::ACK_DRIVER;
use crate::{Buf, Driver};
use pci_testing::Function;
use virtio_bindings::virtio_config::{VIRTIO_CONFIG_S_DRIVER_OK, VIRTIO_CONFIG_S_FEATURES_OK};
use virtio_spec::features::{self, bit};
use virtio_spec::transport::common::CONFIG_MSIX_VECTOR;

/// A device under test.
#[derive(Debug)]
pub struct Virtio<F> {
    pub new: fn() -> F,
    /// `VIRTIO_ID_*`.
    pub id: u16,
    /// Those the device offers.
    pub features: u64,
    /// Each queue's largest size.
    pub sizes: &'static [u16],
    pub nop_queue: u16,
    /// A request with no effect: its buffers and used length.
    pub nop: fn(&mut Driver<F>) -> (Vec<Buf>, u32),
    /// Clears away what nops leave outside the function, frames sent say.
    pub drain: fn(&mut F),
}

pub(crate) const LIVE: u32 = ACK_DRIVER | VIRTIO_CONFIG_S_FEATURES_OK | VIRTIO_CONFIG_S_DRIVER_OK;
/// No MSI-X messages.
pub const NONE: [u32; 0] = [];

impl<F: Function> Virtio<F> {
    pub const fn queues(&self) -> u16 {
        self.sizes.len() as u16
    }

    /// The nop queue's largest size.
    pub const fn qsize(&self) -> u16 {
        self.sizes[self.nop_queue as usize]
    }

    /// Not started.
    pub fn driver(&self) -> Driver<F> {
        Driver::new((self.new)())
    }

    /// Started with every feature offered, the nop queue `size` long.
    pub fn ready(&self, size: u16) -> Driver<F> {
        self.ready_with(self.features, size)
    }

    pub fn ready_with(&self, features: u64, size: u16) -> Driver<F> {
        let mut d = self.driver();
        d.vqs[usize::from(self.nop_queue)] = d.ring(size);
        d.start(features);
        d
    }

    pub const fn offers(&self, feature: u32) -> bool {
        self.features & bit(feature) != 0
    }

    /// Of those it offers, what it may refuse `FEATURES_OK` without.
    pub const fn insisted(&self) -> u64 {
        self.features & features::INSISTED
    }

    /// How many nops queue `q` holds at once.
    pub fn nops_per_ring(&self, d: &mut Driver<F>) -> u16 {
        let size = d.vqs[usize::from(self.nop_queue)].size;
        size / (self.nop)(d).0.len() as u16
    }

    pub fn add_nop(&self, d: &mut Driver<F>) -> (u16, u32) {
        let (bufs, len) = (self.nop)(d);
        (d.add(self.nop_queue, &bufs), len)
    }

    pub fn assert_nop(&self, d: &mut Driver<F>) {
        let (bufs, len) = (self.nop)(d);
        assert_eq!(d.run(self.nop_queue, &bufs), len, "used length");
    }

    /// Up to the point of `DRIVER_OK`, with every feature and the nop
    /// queue alone set up.
    fn up_to_driver_ok(&self, d: &mut Driver<F>) {
        d.set_status(ACK_DRIVER);
        assert!(d.negotiate(self.features));
        d.features = self.features;
        d.set_common(CONFIG_MSIX_VECTOR, 0);
        d.set_queue(self.nop_queue, u32::from(self.nop_queue) + 1);
    }

    /// Sets `DEVICE_NEEDS_RESET` (2.1.2): a head index past the queue.
    fn break_ring(&self, d: &mut Driver<F>) {
        let q = self.nop_queue;
        let size = d.vqs[usize::from(q)].size;
        d.publish(q, size);
        d.kick(q);
    }
}
