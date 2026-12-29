//! What the VMM and its devices count, for whoever reports it.

mod count;
mod counter;
mod histogram;

pub use count::{Count, Value};
pub use counter::Counter;
pub use histogram::{Durations, Histogram};
