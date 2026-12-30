use crate::exit_durations::{self, ExitDurations};
use machine::Labels;
use metrics::Text;
use std::sync::{Arc, Mutex};

/// What a VM's vCPUs count, for as long as it runs: none is kept as it
/// stops.
#[derive(Debug, Default)]
pub struct Metrics(Mutex<Option<Running>>);

/// The metrics of the VM while it runs.
#[derive(Debug)]
pub(crate) struct Running {
    /// What the exits may be to.
    pub labels: Vec<Labels>,
    /// Each vCPU's.
    pub exits: Vec<Arc<ExitDurations>>,
}

impl Metrics {
    pub(crate) fn set(&self, running: Option<Running>) {
        *self.0.lock().unwrap() = running;
    }

    /// Appends them to `out`; nothing if no VM runs.
    pub fn write(&self, out: &mut Text) {
        if let Some(running) = &*self.0.lock().unwrap() {
            exit_durations::write(&running.labels, &running.exits, out);
        }
    }
}
