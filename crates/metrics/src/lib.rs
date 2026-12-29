//! What the VMM and its devices count, for whoever reports it.

use std::iter::Sum;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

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

/// A histogram's buckets are up to 2^FIRST ns, or 64 ns, and up to twice
/// that and so on, to 2^LAST ns, or 1 s; one more is for what is longer.
const FIRST: u32 = 6;
const LAST: u32 = 30;
const BUCKETS: usize = (LAST - FIRST + 2) as usize;

/// How many operations took how long; one thread at a time may record, as
/// with a [`Counter`].
#[derive(Debug, Default)]
pub struct Histogram {
    buckets: [Counter; BUCKETS],
    sum_ns: Counter,
}

impl Histogram {
    pub fn record(&self, duration: Duration) {
        let ns = duration.as_nanos() as u64;
        let power = ns.next_power_of_two().trailing_zeros();
        let bucket = power.clamp(FIRST, LAST + 1) - FIRST;
        self.buckets[bucket as usize].add(1);
        self.sum_ns.add(ns);
    }

    pub fn get(&self) -> Durations {
        Durations {
            counts: self.buckets.each_ref().map(Counter::get),
            sum: Duration::from_nanos(self.sum_ns.get()),
        }
    }
}

/// What a [`Histogram`] held, or the sum of several.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Durations {
    /// How many were in each bucket: one more than there are `bounds`.
    pub counts: [u64; BUCKETS],
    pub sum: Duration,
}

impl Durations {
    /// The longest duration of each bucket but the last.
    pub fn bounds() -> impl Iterator<Item = Duration> {
        (FIRST..=LAST).map(|power| Duration::from_nanos(1 << power))
    }

    pub fn is_empty(&self) -> bool {
        self.counts.iter().all(|&n| n == 0)
    }
}

impl Sum for Durations {
    fn sum<I: Iterator<Item = Self>>(iter: I) -> Self {
        iter.fold(Self::default(), |mut all, part| {
            for (count, n) in all.counts.iter_mut().zip(part.counts) {
                *count += n;
            }
            all.sum += part.sum;
            all
        })
    }
}

/// What a device has counted since it was added, as a Prometheus metric:
/// its name, labels and value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Count {
    pub name: &'static str,
    pub labels: Vec<(&'static str, String)>,
    pub value: Value,
}

/// A [`Count`]'s value; all of a name are of a kind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Value {
    Total(u64),
    Durations(Box<Durations>),
}

impl Value {
    /// Adds another of the same kind.
    pub fn add(&mut self, other: &Self) {
        match (self, other) {
            (Self::Total(all), Self::Total(n)) => *all += n,
            (Self::Durations(all), Self::Durations(d)) => {
                **all = [std::mem::take(&mut **all), (**d).clone()]
                    .into_iter()
                    .sum();
            }
            (Self::Total(_), Self::Durations(_)) | (Self::Durations(_), Self::Total(_)) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bucket_holds_its_bound() {
        let h = Histogram::default();
        assert!(h.get().is_empty());
        for ns in [0, 64, 65, 1 << 30, (1 << 30) + 1, u64::MAX >> 1] {
            h.record(Duration::from_nanos(ns));
        }
        let counts = h.get().counts;
        assert_eq!(counts[..2], [2, 1]);
        assert_eq!(counts[BUCKETS - 2..], [1, 2]);
        assert_eq!(Durations::bounds().count(), BUCKETS - 1);
    }

    #[test]
    fn sums() {
        let h = Histogram::default();
        h.record(Duration::from_micros(3));
        let twice: Durations = [h.get(), h.get()].into_iter().sum();
        assert_eq!(twice.counts.iter().sum::<u64>(), 2);
        assert_eq!(twice.sum, Duration::from_micros(6));
    }
}
