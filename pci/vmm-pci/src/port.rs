use super::bridge::Bridge;
use super::config_space::{PciId, PortType};
use super::{
    Access, Bdf, ConfigRequest, Doorbell, ErrorMessage, Irq, PciDevice, ROOT_PORT, routing,
};
use crate::dma::Requester;
use log::info;
use pci_spec::{self as spec, acs, pcie};
use std::ops::RangeInclusive;
use std::sync::Arc;
use vmm_api::config::{self, PortError, State, Status};

/// Buses firmware leaves for each hot-plug slot, so the OS can number a
/// switch it finds there.
const SLOT_BUSES: u16 = 16;

/// A root port or switch downstream port: a bridge with a hot-plug slot.
#[derive(Debug)]
pub struct Port {
    pub id: String,
    bridge: Bridge,
    msi: u16,
    irq: Irq,
    link: Option<Box<dyn PciDevice>>,
    ejecting: bool,
    asserted: bool,
    /// A root port whose requests an IOMMU translates.
    iommu: bool,
    /// A root port's NUMA node.
    numa: u8,
    /// The ACS Extended Capability.
    acs: u16,
}

impl Port {
    /// With ACS, which can keep the slot's functions from reaching their
    /// peers but through the Root Complex.
    pub fn new(id: &str, pci: PciId, kind: PortType, port: u8, slot: u16, irq: Irq) -> Self {
        let mut bridge = Bridge::new(pci, kind, port, Some(slot));
        let msi = bridge.cfg.msi_cap();
        let cap = bridge.cfg.ext_cap(spec::EXT_CAP_ACS, 1, acs::LEN);
        bridge.cfg.reg(cap + acs::CAP, acs::PORT, acs::PORT << 16);
        Self {
            id: id.to_owned(),
            bridge,
            msi,
            irq,
            link: None,
            ejecting: false,
            asserted: false,
            iommu: false,
            numa: 0,
            acs: cap,
        }
    }

    pub fn root(id: &str, slot: u16, irq: Irq, iommu: bool) -> Self {
        let mut port = Self::new(id, ROOT_PORT, PortType::RootPort, 0, slot, irq);
        port.iommu = iommu;
        port
    }

    /// A root port on NUMA node `numa`'s host bridge.
    #[must_use]
    pub const fn on_node(mut self, numa: u8) -> Self {
        self.numa = numa;
        self
    }

    fn powered(&self) -> bool {
        self.bridge.reg(pcie::SLOTCTL) & pcie::SLOT_POWER_OFF == 0
    }

    fn link_up(&self) -> bool {
        self.bridge.reg(pcie::LINKCTL) & pcie::LINK_ACTIVE != 0
    }

    fn slot_event(&mut self, events: u32, on: bool) {
        self.bridge.update(pcie::SLOTCTL, events << 16, on);
    }

    /// Plugs `dev` in before the guest boots: powered, link up.
    pub fn insert(&mut self, dev: Box<dyn PciDevice>) {
        self.link = Some(dev);
        self.slot_event(pcie::SLOT_PDS, true);
        self.bridge
            .update(pcie::SLOTCTL, pcie::SLOT_POWER_OFF, false);
        self.bridge.update(pcie::LINKCTL, pcie::LINK_ACTIVE, true);
    }

    /// Hot-adds `dev` and presses the attention button, which is how an
    /// OS hears of a new card in a slot that has one; it powers the slot
    /// on. Gives `dev` back if the slot is occupied.
    pub fn plug(&mut self, dev: Box<dyn PciDevice>) -> Result<(), Box<dyn PciDevice>> {
        if self.link.is_some() {
            return Err(dev);
        }
        info!("{}: device present, attention button pressed", self.id);
        self.link = Some(dev);
        self.slot_event(pcie::SLOT_PDS | pcie::SLOT_PDC | pcie::SLOT_ABP, true);
        self.sync_link();
        self.update_irq();
        Ok(())
    }

    /// Presses the attention button, after which the guest powers the
    /// slot off and the device is gone; a slot already off is emptied at
    /// once. False if the slot is empty.
    pub fn unplug(&mut self) -> bool {
        if self.link.is_none() {
            return false;
        }
        if !self.powered() {
            self.remove();
        } else if !self.ejecting {
            // A second press within 5 s would cancel the first.
            info!("{}: attention button pressed", self.id);
            self.ejecting = true;
            self.slot_event(pcie::SLOT_ABP, true);
        }
        self.update_irq();
        true
    }

    /// Empties the slot if its device is gone, as if pulled from it: the
    /// guest hears presence and link state change together, and a Surprise
    /// Down error.
    pub fn detect_removal(&mut self) {
        if self.link.as_ref().is_some_and(|d| !d.present()) {
            info!("{}: surprise removal", self.id);
            self.remove();
            self.sync_link();
            self.bridge.detect(PortError::SurpriseDownError);
            self.update_irq();
        }
    }

    /// As if the port detected `error`; false if it cannot. The Root
    /// Complex's `route_errors` delivers the message it sends.
    pub fn detect(&mut self, error: PortError) -> bool {
        info!("{}: {error}", self.id);
        self.bridge.detect(error)
    }

    /// Logs and signals an ACS Violation by a request from below with
    /// `header`, which the port completed with CA if `completed`
    /// (§6.12.5). The Root Complex's `route_errors` delivers the message
    /// it sends.
    pub fn acs_violation(&mut self, header: [u32; 4], completed: bool) {
        info!("{}: ACS Violation", self.id);
        self.bridge.acs_violation(header, completed);
    }

    fn remove(&mut self) {
        info!("{}: device removed", self.id);
        self.link = None;
        self.ejecting = false;
        self.slot_event(pcie::SLOT_PDS, false);
        self.slot_event(pcie::SLOT_PDC, true);
    }

    fn sync_link(&mut self) {
        let up = self.link.is_some() && self.powered();
        if up == self.link_up() {
            return;
        }
        if up && let Some(dev) = &mut self.link {
            dev.reset();
        }
        info!("{}: link {}", self.id, if up { "up" } else { "down" });
        self.bridge.update(pcie::LINKCTL, pcie::LINK_ACTIVE, up);
        self.slot_event(pcie::SLOT_DLLSC, true);
        if self.ejecting && !self.powered() {
            self.remove();
        }
    }

    /// MSI on each rise of any enabled slot event (`PCIe` 6.7.3.4), and of
    /// an error a root port receives that it is enabled to interrupt for.
    fn update_irq(&mut self) {
        let slot = self.bridge.reg(pcie::SLOTCTL);
        let (ctl, status) = (slot & 0xffff, slot >> 16);
        let enabled = ctl & 0x1f | (ctl >> 12 & 1) << 8;
        let hot_plug = ctl & pcie::SLOT_HPIE != 0 && status & enabled != 0;
        let error = self.bridge.error_interrupt();
        if (hot_plug && !self.asserted || error)
            && let Some((addr, data)) = self.bridge.cfg.msi_message(self.msi)
        {
            self.irq.msi(addr, data);
        }
        self.asserted = hot_plug;
    }

    /// What is in the slot.
    pub fn device(&self) -> Option<config::Device> {
        self.link.as_ref()?.device_config()
    }

    pub fn status(&self, at: Option<Bdf>) -> Status {
        let state = match &self.link {
            None => State::Empty,
            Some(_) if self.ejecting => State::Ejecting,
            Some(_) if self.link_up() => State::On,
            Some(_) => State::Off,
        };
        Status {
            id: self.id.clone(),
            address: at.map(|a| format!("0000:{a}")),
            slot: (self.bridge.reg(pcie::SLOTCAP) >> 19) as u16,
            buses: self.bridge.buses().map(|b| [*b.start(), *b.end()]),
            state,
            device: self.device(),
        }
    }
}

impl PciDevice for Port {
    fn config_request(&mut self, to: ConfigRequest, off: u16, access: Access<'_>) -> bool {
        match to {
            ConfigRequest::Type0 { function: 0, .. } => {
                let write = access.is_write();
                if self.bridge.access(off, access)
                    && let Some(dev) = &mut self.link
                {
                    dev.reset();
                }
                if write {
                    self.sync_link();
                    self.update_irq();
                }
                true
            }
            ConfigRequest::Type0 { .. } => false,
            ConfigRequest::Type1(bdf) => {
                let to = self.bridge.route(bdf).filter(|_| self.link_up());
                match (to, &mut self.link) {
                    (Some(to), Some(dev)) => dev.config_request(to, off, access),
                    _ => false,
                }
            }
        }
    }

    fn memory_request(&mut self, addr: u64, access: Access<'_>) -> bool {
        let forwards = self.bridge.forwards(addr) && self.link_up();
        forwards
            && self
                .link
                .as_mut()
                .is_some_and(|d| d.memory_request(addr, access))
    }

    fn buses(&self) -> Option<RangeInclusive<u8>> {
        self.bridge.buses()
    }

    fn number_buses(&mut self, bus: u8, next: u16) -> u16 {
        let below = match &mut self.link {
            Some(dev) if next <= 255 => dev.number_buses(next as u8, next + 1),
            _ => next,
        };
        self.bridge
            .number(bus, next, below.max(next + SLOT_BUSES - 1))
    }

    fn reset(&mut self) {
        self.bridge.reset();
        self.asserted = false;
        self.ejecting = false;
        if let Some(mut dev) = self.link.take() {
            dev.reset();
            self.insert(dev);
        }
    }

    fn port(&mut self, id: &str) -> Option<&mut Port> {
        if self.id == id {
            return Some(self);
        }
        self.link.as_mut()?.port(id)
    }

    /// Only a root port is a device of its own; a switch gives its ports'.
    fn device_config(&self) -> Option<config::Device> {
        Some(config::Device::RootPort(config::RootPort {
            id: self.id.clone(),
            iommu: self.iommu,
            numa: self.numa,
            device: self.device().map(Box::new),
        }))
    }

    fn doorbells(&self, out: &mut Vec<Doorbell>) {
        if let Some(dev) = self.link.as_ref().filter(|_| self.link_up()) {
            let from = out.len();
            dev.doorbells(out);
            forwarded(&self.bridge, out, from);
        }
    }

    fn requesters(&self, _at: Bdf, out: &mut Vec<(Bdf, Arc<Requester>)>) {
        if let Some(dev) = self.link.as_ref().filter(|_| self.link_up())
            && let Some(bus) = self.bridge.secondary()
        {
            dev.requesters(Bdf::new(bus, 0, 0), out);
        }
    }

    fn iommu(&self) -> bool {
        self.iommu
    }

    fn routing(&self) -> Option<routing::Node> {
        let below = self.link.as_ref().filter(|_| self.link_up());
        Some(routing::Node::Port {
            id: self.id.clone(),
            bridge: self.bridge.routing(),
            acs: self.bridge.cfg.u32(self.acs + acs::CAP) >> 16,
            iommu: self.iommu,
            below: below.and_then(|d| d.routing()).map(Box::new),
        })
    }

    fn route_errors(&mut self, at: Bdf, out: &mut Vec<ErrorMessage>) {
        let mut received = Vec::new();
        let up = self.link_up();
        if let Some(dev) = self.link.as_mut().filter(|_| up)
            && let Some(bus) = self.bridge.secondary()
        {
            dev.route_errors(Bdf::new(bus, 0, 0), &mut received);
        }
        self.bridge.route_errors(at, received, out);
        self.update_irq();
    }

    fn ports(&self, at: Option<Bdf>, out: &mut Vec<Status>) {
        out.push(self.status(at));
        if let Some(dev) = &self.link {
            let below = self.bridge.secondary().map(|bus| Bdf::new(bus, 0, 0));
            dev.ports(below, out);
        }
    }
}

/// Drops the doorbells from `from` on that `bridge` would not forward.
pub(super) fn forwarded(bridge: &Bridge, out: &mut Vec<Doorbell>, from: usize) {
    let mut below = out.split_off(from);
    below.retain(|d| bridge.forwards(d.addr));
    out.append(&mut below);
}
