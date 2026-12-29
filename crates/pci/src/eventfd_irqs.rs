//! MSI and MSI-X for a function that signals each vector on an eventfd.
//!
//! That is how a function under VFIO interrupts. This end keeps the MSI-X
//! table, and the Enable bits software writes, which VFIO does not keep in
//! configuration space; and it sends the messages.

use crate::msi::Msi;
use crate::msix::{Location, Msix};
use crate::vectors::Vectors;
use crate::{Access, MsiSender};
use log::warn;
use pci_spec as spec;
use std::io;
use std::os::fd::BorrowedFd;
use std::sync::{Arc, Mutex};

/// Which capability's vectors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The MSI capability's.
    Msi,
    /// The MSI-X capability's.
    Msix,
}

/// The function, as its interrupts need it.
pub trait Function {
    /// The DW of configuration space at `reg`, as the function has it.
    fn config_u32(&mut self, reg: u16) -> u32;
    /// Has the function signal vector `n` of `kind` on `fds[n]`; none stops
    /// it.
    fn set_irqs(&mut self, kind: Kind, fds: &[BorrowedFd<'_>]) -> io::Result<()>;
}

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

    /// Has `f` signal `n` vectors of `kind`, each calling `fire`.
    fn signal<F, G>(&mut self, f: &mut F, kind: Kind, n: usize, fire: G)
    where
        F: Function + ?Sized,
        G: Fn(usize) + Send + 'static,
    {
        if self.vectors.as_ref().map_or(0, Vectors::len) == n {
            return;
        }
        // Stopped first: its thread takes the state's lock.
        self.vectors = None;
        let started = if n == 0 {
            f.set_irqs(kind, &[])
        } else {
            Vectors::start(n, fire).and_then(|v| {
                f.set_irqs(kind, &v.fds())?;
                self.vectors = Some(v);
                Ok(())
            })
        };
        if let Err(e) = started {
            warn!("{kind:?} with {n} vectors: {e}");
        }
    }
}

/// A function's MSI and MSI-X capabilities, whichever it has.
#[derive(Debug)]
pub struct EventfdIrqs {
    msi: Option<Cap<Msi>>,
    msix: Option<Cap<Msix>>,
}

impl EventfdIrqs {
    /// For the capabilities `f` has, sending their messages to `msi_sender`.
    pub fn new<F: Function + ?Sized>(f: &mut F, msi_sender: &MsiSender) -> Self {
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
    pub fn config_u32(&self, reg: u16, dw: u32) -> u32 {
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
    pub fn config_write<F: Function + ?Sized>(
        &mut self,
        f: &mut F,
        reg: u16,
        value: u32,
        mask: u32,
    ) {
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
            m.signal(f, Kind::Msi, n, move |v| {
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
            m.signal(f, Kind::Msix, n, move |v| state.lock().unwrap().trigger(v));
            m.state.lock().unwrap().set_control(ctl);
        }
    }

    /// Whether `access`, at `off` in BAR `bar`, is to the MSI-X table or
    /// PBA, which this end completes.
    pub fn bar_access(&self, bar: usize, off: u64, access: Access<'_>) -> bool {
        self.msix
            .as_ref()
            .is_some_and(|m| m.state.lock().unwrap().bar_access(bar, off, access))
    }

    /// Stops `f` signalling, and forgets what software wrote.
    pub fn reset<F: Function + ?Sized>(&mut self, f: &mut F) {
        if let Some(m) = &mut self.msi {
            m.signal(f, Kind::Msi, 0, |_| {});
            m.state.lock().unwrap().reset();
        }
        if let Some(m) = &mut self.msix {
            m.signal(f, Kind::Msix, 0, |_| {});
            m.state.lock().unwrap().reset();
        }
    }
}
