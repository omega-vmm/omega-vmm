//! Changes to what is in the hierarchy's slots while the guest runs.

use crate::device_factory::{DeviceFactory, Placement};
use crate::fabric::{Error, Fabric};
use crate::host::Features;
use anyhow::anyhow;
use pci_fabric::port::Port;
use std::sync::Arc;
use vm_config::{PortError, Status};

/// Puts devices in the fabric's ports, and takes them out.
#[derive(Debug)]
pub(crate) struct HotplugController {
    host: Features,
    fabric: Arc<Fabric>,
    factory: DeviceFactory,
}

impl HotplugController {
    pub(crate) const fn new(host: Features, fabric: Arc<Fabric>, factory: DeviceFactory) -> Self {
        Self {
            host,
            fabric,
            factory,
        }
    }

    /// Hot-adds `dev`, with everything below it, to a slot; in place of
    /// what is in it, if anything, as if swapped and its link retrained.
    pub(crate) fn plug(&self, id: &str, mut dev: vm_config::Device) -> Result<Status, Error> {
        dev.give_macs();
        let old = self.fabric.port(id)?.device;
        self.fabric
            .check_ids(std::slice::from_ref(&dev), old.as_ref())?;
        self.host.check(&dev)?;
        if dev.maps_memory() && !self.factory.shares_memory() {
            let e = anyhow!("{dev}: it maps the guest's memory, which takes --shared-memory");
            return Err(Error::Invalid(e));
        }
        let built = self.factory.build(&dev, Placement::Port)?;
        self.fabric
            .change_port(id, |port| port.replace(built, dev.with_empty_ports()))
            .ok_or_else(|| Error::NoPort(id.into()))?;
        self.fabric.port(id)
    }

    /// Presses the slot's attention button; the guest then powers it off.
    pub(crate) fn unplug(&self, id: &str) -> Result<Status, Error> {
        match self.fabric.change_port(id, Port::unplug) {
            None => Err(Error::NoPort(id.into())),
            Some(false) => Err(Error::Empty(id.into())),
            Some(true) => self.fabric.port(id),
        }
    }

    /// As if the port detected `error`, which it reports up the hierarchy.
    pub(crate) fn inject(&self, id: &str, error: PortError) -> Result<Status, Error> {
        match self.fabric.port_error(id, |port| port.detect(error)) {
            None => Err(Error::NoPort(id.into())),
            Some(false) => Err(Error::Invalid(anyhow!("{id} cannot detect {error}"))),
            Some(true) => self.fabric.port(id),
        }
    }
}
