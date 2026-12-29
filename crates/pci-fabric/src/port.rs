use crate::bridge::Bridge;
use crate::{ErrorMessage, Node, PciDevice, ROOT_PORT, routing};
use log::info;
use metrics::{Count, Value};
use pci::config_space::{PciId, PortType};
use pci::dma::Requester;
use pci::{Access, Bdf, ConfigRequest, Doorbell, MsiSender};
use pci_spec::aer::Error;
use pci_spec::{self as spec, acs, pcie};
use std::fmt::Debug;
use std::ops::RangeInclusive;
use std::sync::Arc;

/// Buses firmware leaves for each hot-plug slot, so the OS can number a
/// switch it finds there.
const SLOT_BUSES: u16 = 16;

/// A root port or switch downstream port: a bridge with a hot-plug slot.
#[derive(Debug)]
pub struct Port<C = ()> {
    pub id: String,
    bridge: Bridge,
    msi: u16,
    msi_sender: MsiSender,
    occupant: Option<Occupant<C>>,
    pending: Pending,
    asserted: bool,
    /// A root port whose requests an IOMMU translates.
    iommu: bool,
    acs: u16,
    /// How often it detected each error, by `Error`; kept as it resets.
    errors: [u64; Error::ALL.len()],
}

/// What is in a slot, and what whoever put it there keeps of it.
#[derive(Debug)]
struct Occupant<C> {
    node: Node<C>,
    config: C,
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

impl<C: Debug + Send + 'static> Port<C> {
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
            occupant: None,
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
    fn below(&self) -> Option<&Node<C>> {
        let occupant = self.occupant.as_ref().filter(|_| self.link_up());
        occupant.map(|o| &o.node)
    }

    fn below_mut(&mut self) -> Option<&mut dyn PciDevice> {
        let up = self.link_up();
        let occupant = self.occupant.as_mut().filter(|_| up);
        occupant.map(|o| o.node.device_mut())
    }

    /// What is in the slot, as it was put there.
    pub fn config(&self) -> Option<&C> {
        self.occupant.as_ref().map(|o| &o.config)
    }

    /// Where the device in the slot is: device 0 on the secondary bus.
    fn below_at(&self) -> Option<Bdf> {
        self.bridge.secondary().map(|bus| Bdf::new(bus, 0, 0))
    }

    fn slot_event(&mut self, events: u32, on: bool) {
        self.bridge.update(pcie::SLOTCTL, events << 16, on);
    }

    /// Plugs `node` in before the guest boots: powered, link up.
    pub fn insert<N: Into<Node<C>>>(&mut self, node: N, config: C) {
        let node = node.into();
        self.occupant = Some(Occupant { node, config });
        self.power_on();
    }

    fn power_on(&mut self) {
        self.slot_event(pcie::SLOT_PDS, true);
        self.bridge
            .update(pcie::SLOTCTL, pcie::SLOT_POWER_OFF, false);
        self.bridge.update(pcie::LINKCTL, pcie::LINK_ACTIVE, true);
    }

    /// Hot-adds `node` and presses the attention button, which is how an
    /// OS hears of a new card in a slot that has one; it powers the slot
    /// on. Gives `node` back if the slot is occupied.
    pub fn plug<N: Into<Node<C>>>(&mut self, node: N, config: C) -> Result<(), Node<C>> {
        let node = node.into();
        if self.occupant.is_some() {
            return Err(node);
        }
        info!("{}: device present, attention button pressed", self.id);
        self.occupant = Some(Occupant { node, config });
        self.slot_event(pcie::SLOT_PDS | pcie::SLOT_PDC | pcie::SLOT_ABP, true);
        self.sync_link();
        self.update_irq();
        Ok(())
    }

    /// Puts `node` in the slot in place of what is there, as if the card
    /// were swapped: its link goes down, and the guest, hearing of it,
    /// removes the device it had, which it finds gone, and powers the
    /// slot off; once it powers it on again, the link comes up to `node`.
    /// That is at once, where a button press waits 5 s. Into an empty
    /// slot, plugs `node`.
    pub fn replace<N: Into<Node<C>>>(&mut self, node: N, config: C) {
        let node = node.into();
        if self.occupant.is_none() {
            // Empty: it cannot fail.
            drop(self.plug(node, config));
            return;
        }
        info!("{}: device replaced", self.id);
        self.occupant = Some(Occupant { node, config });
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
        if self.occupant.is_none() {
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
        if (self.occupant.as_ref()).is_some_and(|o| !o.node.device().present()) {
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
        self.occupant = None;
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
        let up = self.occupant.is_some() && self.powered();
        if up == self.link_up() {
            return;
        }
        if up && let Some(o) = &mut self.occupant {
            o.node.device_mut().reset();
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
        let state = match &self.occupant {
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

    pub(crate) fn buses(&self) -> Option<RangeInclusive<u8>> {
        self.bridge.buses()
    }

    pub(crate) fn number_buses(&mut self, bus: u8, next: u16) -> u16 {
        let below = match &mut self.occupant {
            Some(o) if next <= 255 => o.node.number_buses(next as u8, next + 1),
            _ => next,
        };
        self.bridge
            .number(bus, next, below.max(next + SLOT_BUSES - 1))
    }

    /// Port `id`, this or below.
    pub(crate) fn find(&self, id: &str) -> Option<&Self> {
        if self.id == id {
            return Some(self);
        }
        self.occupant.as_ref()?.node.port(id)
    }

    pub(crate) fn find_mut(&mut self, id: &str) -> Option<&mut Self> {
        if self.id == id {
            return Some(self);
        }
        self.occupant.as_mut()?.node.port_mut(id)
    }

    pub(crate) const fn iommu(&self) -> bool {
        self.iommu
    }

    pub(crate) fn routing(&self) -> routing::Node {
        routing::Node::Port {
            id: self.id.clone(),
            bridge: self.bridge.routing(),
            acs: self.bridge.cfg.u32(self.acs + acs::CAP) >> 16,
            iommu: self.iommu,
            below: self.below().and_then(Node::routing).map(Box::new),
        }
    }

    pub(crate) fn ports(&self, at: Option<Bdf>, out: &mut Vec<Status>) {
        out.push(self.status(at));
        if let Some(o) = &self.occupant {
            o.node.ports(self.below_at(), out);
        }
    }
}

impl<C: Debug + Send + 'static> PciDevice for Port<C> {
    fn config_request(&mut self, to: ConfigRequest, off: u16, access: Access<'_>) -> bool {
        match to {
            ConfigRequest::Type0 { function: 0, .. } => {
                let write = access.is_write();
                if self.bridge.access(off, access)
                    && let Some(o) = &mut self.occupant
                {
                    o.node.device_mut().reset();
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

    fn reset(&mut self) {
        self.bridge.reset();
        self.asserted = false;
        self.pending = Pending::Nothing;
        if let Some(o) = &mut self.occupant {
            o.node.device_mut().reset();
            self.power_on();
        }
    }

    fn doorbells(&self, out: &mut Vec<Doorbell>) {
        if let Some(dev) = self.below() {
            let from = out.len();
            dev.device().doorbells(out);
            forwarded(&self.bridge, out, from);
        }
    }

    fn requesters(&self, _at: Bdf, out: &mut Vec<(Bdf, Arc<Requester>)>) {
        if let Some(dev) = self.below()
            && let Some(at) = self.below_at()
        {
            dev.device().requesters(at, out);
        }
    }

    fn set_forwarded(&mut self, forwarded: bool) {
        let forwarded = forwarded && self.bridge.bus_master();
        if let Some(o) = &mut self.occupant {
            o.node.device_mut().set_forwarded(forwarded);
        }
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
        if let Some(o) = &self.occupant {
            o.node.device().counts(out);
        }
    }
}

/// Drops the doorbells from `from` on that `bridge` would not forward.
pub(super) fn forwarded(bridge: &Bridge, out: &mut Vec<Doorbell>, from: usize) {
    let mut below = out.split_off(from);
    below.retain(|d| bridge.forwards(d.addr));
    out.append(&mut below);
}
