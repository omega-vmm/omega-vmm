use std::sync::atomic::{AtomicU64, Ordering};

/// A total that one thread at a time adds to, and any may read. It uses no
/// atomic read-modify-write, so what two add at once may be lost.
#[derive(Debug, Default)]
pub struct Counter(AtomicU64);

impl Counter {
    pub fn add(&self, n: u64) {
        self.0.store(self.get().wrapping_add(n), Ordering::Relaxed);
    }

    pub fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}
