use crate::exit_durations::{self, ExitDurations};
use machine::Labels;
use metrics::Text;
use std::fmt::Debug;
use std::sync::{Arc, Mutex};

/// What a VM's vCPUs and its hypervisor count, for as long as it runs: none
/// is kept as it stops.
#[derive(Debug, Default)]
pub struct Metrics(Mutex<Option<Running>>);

/// The metrics of the VM while it runs.
#[derive(Debug)]
pub(crate) struct Running {
    /// What the exits may be to.
    pub labels: Vec<Labels>,
    /// Each vCPU's.
    pub exits: Vec<Arc<ExitDurations>>,
    /// The VM's, and its vCPUs', where the hypervisor has some.
    pub hypervisor: Vec<Box<dyn Statistics>>,
}

/// What a hypervisor counts.
pub trait Statistics: Debug + Send {
    fn write(&self, out: &mut Text);
}

impl Metrics {
    pub(crate) fn set(&self, running: Option<Running>) {
        *self.0.lock().unwrap() = running;
    }

    /// Appends them to `out`; nothing if no VM runs.
    pub fn write(&self, out: &mut Text) {
        if let Some(running) = &*self.0.lock().unwrap() {
            exit_durations::write(&running.labels, &running.exits, out);
            for statistics in &running.hypervisor {
                statistics.write(out);
            }
        }
    }
}
