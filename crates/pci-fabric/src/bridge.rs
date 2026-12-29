use super::aer::{Aer, ErrorMessage};
use super::routing;
use log::warn;
use pci::config_space::{ConfigSpace, PciId, PortType};
use pci::{Access, Bdf, ConfigRequest};
use pci_spec::aer::Error;
use pci_spec::{self as spec, pcie};
use std::ops::RangeInclusive;

/// The type 1 header, PCI Express Capability and Advanced Error Reporting
/// every switch port and root port has, and the routing they imply.
#[derive(Debug)]
pub(super) struct Bridge {
    pub cfg: ConfigSpace,
    pcie: u16,
    aer: Aer,
}

impl Bridge {
    pub(super) fn new(id: PciId, kind: PortType, port: u8, slot: Option<u16>) -> Self {
        let mut cfg = ConfigSpace::bridge(id);
        let pcie = cfg.pcie_cap(kind, port, slot);
        let aer = Aer::new(&mut cfg, pcie, kind);
        Self { cfg, pcie, aer }
    }

    pub(super) fn reset(&mut self) {
        self.cfg.reset();
        self.aer.reset();
    }

    /// False if the port cannot detect `error`.
    pub(super) fn detect(&mut self, error: Error) -> bool {
        self.aer.detect(&mut self.cfg, error, None)
    }

    /// §2.7.2.1: the port received a poisoned TLP of `header` from below.
    pub(super) fn poisoned(&mut self, header: [u32; 4]) {
        let parity = spec::STATUS_DETECTED_PARITY_ERROR;
        self.cfg.update(spec::SECONDARY_STATUS, parity, true);
        self.aer
            .detect(&mut self.cfg, Error::PoisonedTlpReceived, Some(header));
    }

    /// §6.12.5: the port completed the request with CA if `completed`.
    pub(super) fn acs_violation(&mut self, header: [u32; 4], completed: bool) {
        let abort = spec::STATUS_SIGNALED_TARGET_ABORT;
        self.cfg.update(spec::SECONDARY_STATUS, abort, true);
        self.aer.acs_violation(&mut self.cfg, header, completed);
    }

    /// Routes Error Messages: this bridge's, at `at`, and those `received`
    /// from below.
    pub(super) fn route_errors(
        &mut self,
        at: Bdf,
        received: Vec<ErrorMessage>,
        out: &mut Vec<ErrorMessage>,
    ) {
        self.aer.route(&mut self.cfg, at, received, out);
    }

    /// Whether a root port is to interrupt for errors received.
    pub(super) fn error_interrupt(&mut self) -> bool {
        self.aer.interrupt(&self.cfg)
    }

    /// Accesses the bridge's own registers; true if a write starts a
    /// secondary bus reset.
    pub(super) fn access(&mut self, off: u16, access: Access<'_>) -> bool {
        let before = self.secondary_bus_reset();
        self.cfg.access(off, access);
        !before && self.secondary_bus_reset()
    }

    pub(super) fn buses(&self) -> Option<RangeInclusive<u8>> {
        let n = self.cfg.u32(spec::BUS_NUMBERS);
        let (secondary, subordinate) = ((n >> 8) as u8, (n >> 16) as u8);
        (secondary != 0).then_some(secondary..=subordinate)
    }

    pub(super) fn secondary(&self) -> Option<u8> {
        self.buses().map(|b| *b.start())
    }

    /// Sets the bus numbers as firmware would: they read back as written,
    /// within u8, or stay unassigned past bus 255.
    pub(super) fn number(&mut self, bus: u8, next: u16, last: u16) -> u16 {
        if next > 255 {
            warn!("out of bus numbers");
            return next - 1;
        }
        let last = last.min(255);
        let n = u32::from(last) << 16 | u32::from(next) << 8 | u32::from(bus);
        self.cfg.set_u32(spec::BUS_NUMBERS, n);
        last
    }

    pub(super) fn forwards(&self, addr: u64) -> bool {
        self.windows().iter().any(|w| w.contains(&addr))
    }

    /// The memory and prefetchable memory windows.
    fn windows(&self) -> Vec<RangeInclusive<u64>> {
        if !self.cfg.mem_enabled() {
            return Vec::new();
        }
        let window = |lo: u32, hi_base: u32, hi_limit: u32| {
            let base = u64::from(hi_base) << 32 | u64::from(lo & 0xfff0) << 16;
            let limit = u64::from(hi_limit) << 32 | u64::from(lo & 0xfff0_0000) | 0xf_ffff;
            base..=limit
        };
        let mem = window(self.cfg.u32(spec::MEM_WINDOW), 0, 0);
        let pref = window(
            self.cfg.u32(spec::PREF_WINDOW),
            self.cfg.u32(spec::PREF_BASE_HI),
            self.cfg.u32(spec::PREF_LIMIT_HI),
        );
        vec![mem, pref]
    }

    pub(super) fn routing(&self) -> routing::Bridge {
        routing::Bridge {
            windows: self.windows(),
            buses: self.buses(),
            bus_master: self.bus_master(),
        }
    }

    /// Whether it forwards requests from below.
    pub(super) fn bus_master(&self) -> bool {
        self.cfg.u32(spec::COMMAND) & spec::CMD_BUS_MASTER != 0
    }

    /// A register of the PCI Express Capability.
    pub(super) fn reg(&self, off: u16) -> u32 {
        self.cfg.u32(self.pcie + off)
    }

    pub(super) fn update(&mut self, off: u16, mask: u32, on: bool) {
        self.cfg.update(self.pcie + off, mask, on);
    }

    fn secondary_bus_reset(&self) -> bool {
        self.cfg.u32(spec::BRIDGE_CONTROL) & spec::BRIDGE_SBR != 0
    }

    /// How `bdf` crosses the link below: the device on it is device 0
    /// unless ARI makes its device number part of the function number.
    pub(super) fn route(&self, bdf: Bdf) -> Option<ConfigRequest> {
        let buses = self.buses()?;
        if bdf.bus == *buses.start() {
            let ari = self.reg(pcie::DEVCTL2) & pcie::ARI_FORWARDING != 0;
            (bdf.devfn < 8 || ari).then_some(ConfigRequest::Type0 {
                bus: bdf.bus,
                function: bdf.devfn,
            })
        } else {
            buses
                .contains(&bdf.bus)
                .then_some(ConfigRequest::Type1(bdf))
        }
    }
}
