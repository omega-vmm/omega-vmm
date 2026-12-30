use metrics::Counter;
use pci::msix::Msix;
use std::sync::atomic::{AtomicU8, AtomicU16, Ordering};
use std::sync::{Arc, Mutex};

use virtio_bindings::virtio_config::VIRTIO_CONFIG_S_NEEDS_RESET;

use virtio_spec::transport::{ISR_CONFIG, ISR_QUEUE, NO_VECTOR};

/// How a device's workers interrupt the driver.
#[derive(Clone, Debug)]
pub(crate) struct Interrupt(pub(crate) Arc<Signals>);

/// What an interrupt tells the driver, shared by every worker.
#[derive(Debug)]
pub(crate) struct Signals {
    pub(crate) msix: Mutex<Msix>,
    pub(crate) isr: AtomicU8,
    pub(crate) needs_reset: AtomicU8,
    pub(crate) config_vector: AtomicU16,
    pub(crate) queue_vectors: Box<[AtomicU16]>,
    /// How often the device needed a reset, kept as it resets.
    pub(crate) resets_needed: Counter,
    pub(crate) queue_counts: Box<[QueueCounts]>,
}

/// What a virtqueue's worker counts, kept as the device resets. On a cache
/// line of its own, as others write other queues'.
#[derive(Debug, Default)]
#[repr(align(64))]
pub(crate) struct QueueCounts {
    /// Notifications from the driver, each an exit from the guest.
    pub(crate) notifications: Counter,
    /// Chains given back to the driver.
    pub(crate) used: Counter,
    pub(crate) interrupts: Counter,
    /// Interrupts that the driver had asked not to have.
    pub(crate) suppressed: Counter,
}

impl Interrupt {
    /// By `msix`, of a device with `queues` queues.
    pub(crate) fn new(msix: Msix, queues: usize) -> Self {
        Self(Arc::new(Signals {
            msix: Mutex::new(msix),
            isr: AtomicU8::new(0),
            needs_reset: AtomicU8::new(0),
            config_vector: AtomicU16::new(NO_VECTOR),
            queue_vectors: (0..queues).map(|_| AtomicU16::new(NO_VECTOR)).collect(),
            resets_needed: Counter::default(),
            queue_counts: (0..queues).map(|_| QueueCounts::default()).collect(),
        }))
    }

    pub(crate) fn queue(&self, q: usize) {
        self.0.isr.fetch_or(ISR_QUEUE as u8, Ordering::AcqRel);
        self.send(self.0.queue_vectors[q].load(Ordering::Acquire));
    }

    pub(crate) fn counts(&self, q: usize) -> &QueueCounts {
        &self.0.queue_counts[q]
    }

    /// Sets `DEVICE_NEEDS_RESET` and says the configuration changed.
    pub(crate) fn needs_reset(&self) {
        let bit = VIRTIO_CONFIG_S_NEEDS_RESET as u8;
        if self.0.needs_reset.swap(bit, Ordering::AcqRel) == 0 {
            self.0.resets_needed.add(1);
            self.config_changed();
        }
    }

    pub(crate) fn config_changed(&self) {
        self.0.isr.fetch_or(ISR_CONFIG as u8, Ordering::AcqRel);
        self.send(self.0.config_vector.load(Ordering::Acquire));
    }

    fn send(&self, vector: u16) {
        if vector != NO_VECTOR {
            self.0.msix.lock().unwrap().trigger(usize::from(vector));
        }
    }

    pub(crate) fn vectors(&self) -> u16 {
        self.0.msix.lock().unwrap().vectors() as u16
    }

    pub(crate) fn reset(&self) {
        self.0.isr.store(0, Ordering::Release);
        self.0.needs_reset.store(0, Ordering::Release);
        self.0.config_vector.store(NO_VECTOR, Ordering::Release);
        for v in &self.0.queue_vectors {
            v.store(NO_VECTOR, Ordering::Release);
        }
    }
}
