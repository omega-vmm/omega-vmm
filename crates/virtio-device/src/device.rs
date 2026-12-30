use crate::{Virtqueue, Workers};
use metrics::Count;
use std::fmt;
use std::io;

use virtio_bindings::virtio_ring::{VIRTIO_RING_F_EVENT_IDX, VIRTIO_RING_F_INDIRECT_DESC};
use virtio_spec::features::bit;

/// The ring features `Virtqueue` implements.
pub(crate) const RING_FEATURES: u64 =
    bit(VIRTIO_RING_F_EVENT_IDX) | bit(VIRTIO_RING_F_INDIRECT_DESC);

/// What every device whose queues are `Virtqueue`s offers: the features the
/// platform requires, and those of its rings.
#[cfg(test)]
pub(crate) const COMMON_FEATURES: u64 = virtio_spec::platform::REQUIRED | RING_FEATURES;

/// What a virtio device is beyond its transport.
pub trait VirtioDevice: Send + fmt::Debug {
    /// For the log and metrics: what it is, and what of the host's it is on.
    fn name(&self) -> String;
    /// `VIRTIO_ID_*`.
    fn device_type(&self) -> u32;
    /// PCI class code.
    fn class_code(&self) -> u32;
    fn features(&self) -> u64 {
        0
    }
    /// Those of `RING_FEATURES` that what serves the queues has.
    fn ring_features(&self) -> u64 {
        RING_FEATURES
    }
    /// The most entries each queue takes.
    fn queue_max_sizes(&self) -> &[u16];
    /// Reads the device configuration space at `offset`.
    fn read_config(&self, _offset: u64, data: &mut [u8]) {
        data.fill(0);
    }
    /// Changes when the device configuration does, but for what the driver
    /// writes or asks for.
    fn config_generation(&self) -> u8 {
        0
    }
    fn write_config(&mut self, _offset: u64, _data: &[u8]) {}
    /// Starts the device on its queues, those the driver left disabled
    /// never having work; `workers` stop at reset.
    fn activate(
        &mut self,
        features: u64,
        queues: Vec<Virtqueue>,
        workers: &mut Workers,
    ) -> io::Result<()>;
    /// After the workers have stopped.
    fn reset(&mut self) {}
    /// Appends what it has counted.
    fn counts(&self, _out: &mut Vec<Count>) {}
}

/// Reads `data` from `src` at `off`, zeros past its end.
pub(crate) fn read(src: &[u8], off: u64, data: &mut [u8]) {
    for (i, b) in data.iter_mut().enumerate() {
        *b = src.get(off as usize + i).copied().unwrap_or(0);
    }
}

/// A device configuration structure from `virtio_bindings`.
///
/// # Safety
///
/// The type is `repr(C, packed)`, so it has no padding.
pub(crate) unsafe trait DeviceConfig: Sized {
    fn as_bytes(&self) -> &[u8] {
        // SAFETY: with no padding, every byte is initialized.
        unsafe { std::slice::from_raw_parts(std::ptr::from_ref(self).cast(), size_of::<Self>()) }
    }
}

// SAFETY: both are `repr(C, packed)`.
unsafe impl DeviceConfig for virtio_bindings::virtio_blk::virtio_blk_config {}

// SAFETY: as above.
unsafe impl DeviceConfig for virtio_bindings::virtio_net::virtio_net_config {}
