//! MSI and MSI-X, each vector of which VFIO signals on an eventfd.
//!
//! This end keeps the MSI-X table, and the Enable bits software writes,
//! which VFIO does not keep in configuration space; and it sends the
//! messages.

use crate::Vfio;
use crate::msi::Msi;
use crate::vectors::Vectors;
use log::warn;
use pci::msix::{Location, Msix};
use pci::{Access, MsiSender};
use pci_spec as spec;
use std::sync::{Arc, Mutex};
use vfio_bindings::bindings::vfio::{
    VFIO_PCI_MSI_IRQ_INDEX as MSI, VFIO_PCI_MSIX_IRQ_INDEX as MSIX,
};

#[derive(Debug)]
struct Cap<T> {
    at: u16,
    state: Arc<Mutex<T>>,
    /// While any of its vectors are enabled.
    vectors: Option<Vectors>,
}

impl<T> Cap<T> {
    fn new(at: u16, state: T) -> Self {
        Self {
            at,
            state: Arc::new(Mutex::new(state)),
            vectors: None,
        }
    }

    /// Has `f` signal `n` vectors of interrupt `index`, each calling `fire`.
    fn signal<F>(&mut self, f: &mut dyn Vfio, index: u32, n: usize, fire: F)
    where
        F: Fn(usize) + Send + 'static,
    {
        if self.vectors.as_ref().map_or(0, Vectors::len) == n {
            return;
        }
        // Stopped first: its thread takes the state's lock.
        self.vectors = None;
        let started = if n == 0 {
            f.set_irqs(index, &[])
        } else {
            Vectors::start(n, fire).and_then(|v| {
                f.set_irqs(index, &v.fds())?;
                self.vectors = Some(v);
                Ok(())
            })
        };
        if let Err(e) = started {
            warn!(
                "{} with {n} vectors: {e}",
                if index == MSI { "MSI" } else { "MSI-X" }
            );
        }
    }
}

/// A function's MSI and MSI-X capabilities, whichever it has.
#[derive(Debug)]
pub(crate) struct Irqs {
    msi: Option<Cap<Msi>>,
    msix: Option<Cap<Msix>>,
}

impl Irqs {
    /// For the capabilities `f` has, sending their messages to `msi_sender`.
    pub(crate) fn new(f: &mut dyn Vfio, msi_sender: &MsiSender) -> Self {
        let msi = spec::find_cap(|reg| f.config_u32(reg), spec::CAP_MSI)
            .map(|at| Cap::new(at, Msi::new(at, msi_sender.clone())));
        let msix = spec::find_cap(|reg| f.config_u32(reg), spec::CAP_MSIX).map(|at| {
            let vectors = spec::msix::table_size(f.config_u32(at)) as u16;
            let table = Location::from_register(f.config_u32(at + spec::msix::TABLE));
            let pba = Location::from_register(f.config_u32(at + spec::msix::PBA));
            Cap::new(at, Msix::new(vectors, table, pba, msi_sender.clone()))
        });
        Self { msi, msix }
    }

    /// `dw`, the function's DW at `reg`, with the Enable bits software last
    /// wrote.
    pub(crate) fn config_u32(&self, reg: u16, dw: u32) -> u32 {
        if let Some(m) = self.msi.as_ref().filter(|m| m.at == reg) {
            return m.state.lock().unwrap().control(dw);
        }
        if let Some(m) = self.msix.as_ref().filter(|m| m.at == reg) {
            return m.state.lock().unwrap().control(dw);
        }
        dw
    }

    /// Follows software's write of the bytes of `value` in `mask` at `reg`,
    /// which `f` has taken.
    pub(crate) fn config_write(&mut self, f: &mut dyn Vfio, reg: u16, value: u32, mask: u32) {
        if let Some(m) = &mut self.msi
            && m.state.lock().unwrap().contains(reg)
        {
            let n = {
                let mut state = m.state.lock().unwrap();
                if m.at == reg {
                    let ctl = state.control(0) & !mask | value & mask;
                    state.set_control(ctl);
                }
                state.sync(|reg| f.config_u32(reg));
                state.vectors() as usize
            };
            let state = Arc::clone(&m.state);
            m.signal(f, MSI, n, move |v| {
                state.lock().unwrap().trigger(v as u32);
            });
        }
        if let Some(m) = self.msix.as_mut().filter(|m| m.at == reg) {
            let (ctl, n) = {
                let state = m.state.lock().unwrap();
                let ctl = state.control(f.config_u32(reg)) & !mask | value & mask;
                let enabled = ctl & spec::msix::ENABLE != 0;
                (ctl, if enabled { state.vectors() } else { 0 })
            };
            let state = Arc::clone(&m.state);
            m.signal(f, MSIX, n, move |v| state.lock().unwrap().trigger(v));
            m.state.lock().unwrap().set_control(ctl);
        }
    }

    /// Whether `access`, at `off` in BAR `bar`, is to the MSI-X table or
    /// PBA, which this end completes.
    pub(crate) fn bar_access(&self, bar: usize, off: u64, access: Access<'_>) -> bool {
        self.msix
            .as_ref()
            .is_some_and(|m| m.state.lock().unwrap().bar_access(bar, off, access))
    }

    /// Stops `f` signalling, and forgets what software wrote.
    pub(crate) fn reset(&mut self, f: &mut dyn Vfio) {
        if let Some(m) = &mut self.msi {
            m.signal(f, MSI, 0, |_| {});
            m.state.lock().unwrap().reset();
        }
        if let Some(m) = &mut self.msix {
            m.signal(f, MSIX, 0, |_| {});
            m.state.lock().unwrap().reset();
        }
    }
}
