use super::bridge::Bridge;
use super::{ErrorMessage, PciDevice, ROOT_PORT, routing};
use log::info;
use metrics::{Count, Value};
use pci::config_space::{PciId, PortType};
use pci::dma::Requester;
use pci::{Access, Bdf, ConfigRequest, Doorbell, MsiSender};
use pci_spec::aer::Error;
use pci_spec::{self as spec, acs, pcie};
use std::ops::RangeInclusive;
use std::sync::Arc;

/// Buses firmware leaves for each hot-plug slot, so the OS can number a
/// switch it finds there.
const SLOT_BUSES: u16 = 16;

/// A root port or switch downstream port: a bridge with a hot-plug slot.
#[derive(Debug)]
pub struct Port {
    pub id: String,
    bridge: Bridge,
    msi: u16,
    msi_sender: MsiSender,
    link: Option<Box<dyn PciDevice>>,
    pending: Pending,
    asserted: bool,
    /// A root port whose requests an IOMMU translates.
    iommu: bool,
    acs: u16,
    /// How often it detected each error, by `Error`; kept as it resets.
    errors: [u64; Error::ALL.len()],
}

/// A port as it is now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub id: String,
    /// None until its bus is numbered.
    pub address: Option<Bdf>,
    pub slot: u16,
    /// The buses below, once numbered.
    pub buses: Option<RangeInclusive<u8>>,
    pub state: State,
}

/// The state of a port's slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Empty,
    /// Powered, link up.
    On,
    /// Occupied, powered off.
    Off,
    /// Attention button pressed; the guest has yet to power the slot off.
    Ejecting,
}

/// What a slot waits for the guest to power it off for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pending {
    Nothing,
    /// The attention button was pressed: the device goes.
    Eject,
    /// The card was swapped: its link is down until then.
    Swap,
}

impl Port {
    pub fn new(
        id: &str,
        pci: PciId,
        kind: PortType,
        port: u8,
        slot: u16,
        msi_sender: MsiSender,
    ) -> Self {
        let mut bridge = Bridge::new(pci, kind, port, Some(slot));
        let msi = bridge.cfg.msi_cap();
        let cap = bridge.cfg.ext_cap(spec::EXT_CAP_ACS, 1, acs::LEN);
        bridge.cfg.reg(cap + acs::CAP, acs::PORT, acs::PORT << 16);
        Self {
            id: id.to_owned(),
            bridge,
            msi,
            msi_sender,
            link: None,
            pending: Pending::Nothing,
            asserted: false,
            iommu: false,
            acs: cap,
            errors: [0; Error::ALL.len()],
        }
    }

    pub fn root(id: &str, slot: u16, msi_sender: MsiSender, iommu: bool) -> Self {
        let mut port = Self::new(id, ROOT_PORT, PortType::RootPort, 0, slot, msi_sender);
        port.iommu = iommu;
        port
    }

    fn powered(&self) -> bool {
        self.bridge.reg(pcie::SLOTCTL) & pcie::SLOT_POWER_OFF == 0
    }

    fn link_up(&self) -> bool {
        self.bridge.reg(pcie::LINKCTL) & pcie::LINK_ACTIVE != 0
    }

    /// The device in the slot, if its link is up.
    fn below(&self) -> Option<&dyn PciDevice> {
        self.link.as_deref().filter(|_| self.link_up())
    }

    fn below_mut(&mut self) -> Option<&mut (dyn PciDevice + 'static)> {
        let up = self.link_up();
        self.link.as_deref_mut().filter(|_| up)
    }

    /// Where the device in the slot is: device 0 on the secondary bus.
    fn below_at(&self) -> Option<Bdf> {
        self.bridge.secondary().map(|bus| Bdf::new(bus, 0, 0))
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

    /// Puts `dev` in the slot in place of what is there, as if the card
    /// were swapped: its link goes down, and the guest, hearing of it,
    /// removes the device it had, which it finds gone, and powers the
    /// slot off; once it powers it on again, the link comes up to `dev`.
    /// That is at once, where a button press waits 5 s. Into an empty
    /// slot, plugs `dev`.
    pub fn replace(&mut self, dev: Box<dyn PciDevice>) {
        if self.link.is_none() {
            // Empty: it cannot fail.
            drop(self.plug(dev));
            return;
        }
        info!("{}: device replaced", self.id);
        self.link = Some(dev);
        self.pending = Pending::Nothing;
        if self.link_up() {
            info!("{}: link down", self.id);
            self.pending = Pending::Swap;
            self.bridge.update(pcie::LINKCTL, pcie::LINK_ACTIVE, false);
            self.slot_event(pcie::SLOT_DLLSC, true);
        }
        self.update_irq();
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
        } else if self.pending != Pending::Eject {
            // A second press within 5 s would cancel the first.
            info!("{}: attention button pressed", self.id);
            self.pending = Pending::Eject;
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
            self.count(Error::SurpriseDownError);
            self.bridge.detect(Error::SurpriseDownError);
            self.update_irq();
        }
    }

    /// As if the port detected `error`; false if it cannot. The Root
    /// Complex's `route_errors` delivers the message it sends.
    pub fn detect(&mut self, error: Error) -> bool {
        info!("{}: {error}", self.id);
        let detected = self.bridge.detect(error);
        if detected {
            self.count(error);
        }
        detected
    }

    const fn count(&mut self, error: Error) {
        self.errors[error as usize] += 1;
    }

    /// The Root Complex's `route_errors` delivers the message it sends.
    pub fn acs_violation(&mut self, header: [u32; 4], completed: bool) {
        info!("{}: ACS Violation", self.id);
        self.count(Error::AcsViolation);
        self.bridge.acs_violation(header, completed);
    }

    /// The device sent a poisoned TLP of `header`. The Root Complex's
    /// `route_errors` delivers the message this sends.
    pub fn poisoned(&mut self, header: [u32; 4]) {
        info!("{}: poisoned TLP", self.id);
        self.count(Error::PoisonedTlpReceived);
        self.bridge.poisoned(header);
    }

    fn remove(&mut self) {
        info!("{}: device removed", self.id);
        self.link = None;
        self.pending = Pending::Nothing;
        self.slot_event(pcie::SLOT_PDS, false);
        self.slot_event(pcie::SLOT_PDC, true);
    }

    fn sync_link(&mut self) {
        if self.pending == Pending::Swap {
            if self.powered() {
                return;
            }
            self.pending = Pending::Nothing;
        }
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
        if self.pending == Pending::Eject && !self.powered() {
            self.remove();
        }
    }

    /// MSI on each rise of any enabled slot event (`PCIe` 6.7.3.4), and of
    /// an error a root port receives that it is enabled to interrupt for.
    fn update_irq(&mut self) {
        let slot = self.bridge.reg(pcie::SLOTCTL);
        let (ctl, status) = (slot & 0xffff, slot >> 16);
        let dllsc = if ctl & pcie::SLOT_DLLSCE != 0 {
            pcie::SLOT_DLLSC
        } else {
            0
        };
        let enabled = ctl & 0x1f | dllsc;
        let hot_plug = ctl & pcie::SLOT_HPIE != 0 && status & enabled != 0;
        let error = self.bridge.error_interrupt();
        if (hot_plug && !self.asserted || error)
            && let Some((addr, data)) = self.bridge.cfg.msi_message(self.msi)
        {
            self.msi_sender.send(addr, data);
        }
        self.asserted = hot_plug;
    }

    pub fn status(&self, at: Option<Bdf>) -> Status {
        let state = match &self.link {
            None => State::Empty,
            Some(_) if self.pending == Pending::Eject => State::Ejecting,
            Some(_) if self.link_up() => State::On,
            Some(_) => State::Off,
        };
        Status {
            id: self.id.clone(),
            address: at,
            slot: (self.bridge.reg(pcie::SLOTCAP) >> 19) as u16,
            buses: self.bridge.buses(),
            state,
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
                let to = self.bridge.route(bdf);
                match (to, self.below_mut()) {
                    (Some(to), Some(dev)) => dev.config_request(to, off, access),
                    _ => false,
                }
            }
        }
    }

    fn memory_request(&mut self, addr: u64, access: Access<'_>) -> bool {
        self.bridge.forwards(addr)
            && self
                .below_mut()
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
        self.pending = Pending::Nothing;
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

    fn doorbells(&self, out: &mut Vec<Doorbell>) {
        if let Some(dev) = self.below() {
            let from = out.len();
            dev.doorbells(out);
            forwarded(&self.bridge, out, from);
        }
    }

    fn requesters(&self, _at: Bdf, out: &mut Vec<(Bdf, Arc<Requester>)>) {
        if let Some(dev) = self.below()
            && let Some(at) = self.below_at()
        {
            dev.requesters(at, out);
        }
    }

    fn set_forwarded(&mut self, forwarded: bool) {
        let forwarded = forwarded && self.bridge.bus_master();
        if let Some(dev) = &mut self.link {
            dev.set_forwarded(forwarded);
        }
    }

    fn iommu(&self) -> bool {
        self.iommu
    }

    fn routing(&self) -> Option<routing::Node> {
        Some(routing::Node::Port {
            id: self.id.clone(),
            bridge: self.bridge.routing(),
            acs: self.bridge.cfg.u32(self.acs + acs::CAP) >> 16,
            iommu: self.iommu,
            below: self.below().and_then(PciDevice::routing).map(Box::new),
        })
    }

    fn route_errors(&mut self, at: Bdf, out: &mut Vec<ErrorMessage>) {
        let mut received = Vec::new();
        if let Some(at) = self.below_at()
            && let Some(dev) = self.below_mut()
        {
            dev.route_errors(at, &mut received);
        }
        self.bridge.route_errors(at, received, out);
        self.update_irq();
    }

    /// Errors not seen yet too: a rate needs the 0 before the first.
    fn counts(&self, out: &mut Vec<Count>) {
        out.extend(Error::ALL.iter().map(|&error| Count {
            name: "pcie_port_errors_total",
            labels: vec![("port", self.id.clone()), ("error", error.to_string())],
            value: Value::Total(self.errors[error as usize]),
        }));
        if let Some(dev) = &self.link {
            dev.counts(out);
        }
    }

    fn ports(&self, at: Option<Bdf>, out: &mut Vec<Status>) {
        out.push(self.status(at));
        if let Some(dev) = &self.link {
            dev.ports(self.below_at(), out);
        }
    }
}

/// Drops the doorbells from `from` on that `bridge` would not forward.
pub(super) fn forwarded(bridge: &Bridge, out: &mut Vec<Doorbell>, from: usize) {
    let mut below = out.split_off(from);
    below.retain(|d| bridge.forwards(d.addr));
    out.append(&mut below);
}
