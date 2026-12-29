//! The I/O that a change of a function's mappings waits for.

use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};

/// I/O that has begun: until this drops, no change that takes a mapping
/// away returns, so what the I/O looked up stays the function's to reach.
///
/// It is a read-side critical section of sleepable RCU (SRCU), as Linux has
/// it, and such a change waits for a grace period: for the I/O that began
/// before it, however much begins meanwhile. Unlike a lock's, sections nest
/// while a change waits, and may end on another thread.
#[derive(Debug)]
pub struct InFlight {
    readers: Arc<Readers>,
    epoch: u64,
}

impl InFlight {
    /// Changes when a mapping is taken away: what was looked up in another
    /// epoch may no longer be the function's to reach.
    pub const fn epoch(&self) -> u64 {
        self.epoch
    }

    pub(super) fn is_of(&self, readers: &Arc<Readers>) -> bool {
        Arc::ptr_eq(&self.readers, readers)
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        let mut epochs = self.readers.epochs.lock().unwrap();
        let count = &mut epochs.count[parity(self.epoch)];
        *count -= 1;
        // A change waits for this epoch only once it has begun the next.
        if *count == 0 && epochs.now != self.epoch {
            self.readers.drained.notify_all();
        }
    }
}

const fn parity(epoch: u64) -> usize {
    (epoch % 2) as usize
}

/// The I/O in flight through one `Memory`, or by one device, on cache lines
/// of its own.
#[derive(Debug, Default)]
#[repr(align(128))]
pub struct Readers {
    epochs: Mutex<Epochs>,
    /// No I/O of some epoch is left.
    drained: Condvar,
}

#[derive(Debug, Default)]
struct Epochs {
    now: u64,
    /// How much I/O began in this epoch and the one before, by parity.
    count: [usize; 2],
}

impl Readers {
    /// Begins I/O, which looks up what it uses once this returns.
    pub fn begin(self: &Arc<Self>) -> InFlight {
        let mut epochs = self.epochs.lock().unwrap();
        let epoch = epochs.now;
        epochs.count[parity(epoch)] += 1;
        InFlight {
            readers: Arc::clone(self),
            epoch,
        }
    }

    /// Waits for the I/O that has begun. Not for two changes at once: the
    /// epoch before this one is to have none left.
    pub fn synchronize(&self) {
        let mut epochs = self.epochs.lock().unwrap();
        let before = parity(epochs.now);
        epochs.now += 1;
        drop(self.drained.wait_while(epochs, |e| e.count[before] > 0));
    }
}

/// Those of every `Memory` of a function.
#[derive(Debug, Default)]
pub(super) struct AllReaders(Mutex<Vec<Weak<Readers>>>);

impl AllReaders {
    pub(super) fn add(&self) -> Arc<Readers> {
        let new = Arc::default();
        let mut all = self.0.lock().unwrap();
        all.retain(|r| r.strong_count() > 0);
        all.push(Arc::downgrade(&new));
        new
    }

    /// Waits for the I/O that has begun, for one change at a time, as
    /// `_changing` proves.
    pub(super) fn synchronize(&self, _changing: &MutexGuard<'_, ()>) {
        let all = self.0.lock().unwrap().clone();
        for readers in all.iter().filter_map(Weak::upgrade) {
            readers.synchronize();
        }
    }
}
