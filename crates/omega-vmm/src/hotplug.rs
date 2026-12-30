//! Changes to what is in the hierarchy's slots, and to the guest's memory,
//! while the guest runs.

use crate::api::Vmm;
use crate::device_factory::NO_IOMMU;
use crate::fabric::Error;
use anyhow::anyhow;
use pci::config_space::PortType;
use pci_fabric::port::Port;
use virtio_device::HotplugMemory;
use vm_config::{Memory, MemoryHotplug, NO_FS, PortError, Size, Status};

/// The API handles one request at a time, so nothing else fills a slot, or
/// takes IDs, between the check and the change.
impl Vmm {
    /// Hot-adds `dev`, with everything below it, to an empty slot.
    pub(crate) fn plug(&self, id: &str, mut dev: vm_config::Device) -> Result<Status, Error> {
        // Before it is built, which may take hold of what the one there has.
        if self.fabric.port(id)?.device.is_some() {
            return Err(Error::Occupied(id.into()));
        }
        dev.give_macs();
        self.fabric.check_ids(std::slice::from_ref(&dev))?;
        self.host.check(&dev)?;
        if dev.bypasses_iommu() && self.fabric.behind_iommu(id) {
            return Err(Error::Invalid(anyhow!("{id}: {NO_IOMMU}")));
        }
        if dev.bypasses_iommu() && self.hotplug_memory.is_some() {
            return Err(Error::Invalid(anyhow!(NO_FS)));
        }
        if dev.maps_memory() && !self.factory.shares_memory() {
            let e = anyhow!("{dev}: it maps the guest's memory, which takes --shared-memory");
            return Err(Error::Invalid(e));
        }
        let built = self.factory.build(&dev, PortType::Endpoint)?;
        self.fabric
            .change_port(id, |port| port.plug(built, dev.with_empty_ports()))
            .ok_or_else(|| Error::NoPort(id.into()))?
            .map_err(|_| Error::Occupied(id.into()))?;
        self.fabric.port(id)
    }

    pub(crate) fn memory(&self) -> Result<Memory, Error> {
        let (memory, hotplug) = self.hotplug_memory()?;
        let of = |plugged| Size(self.vm.memory.0 + plugged);
        Ok(Memory {
            boot: self.vm.memory,
            max: hotplug.max,
            requested: of(memory.requested()),
            size: of(memory.plugged()),
        })
    }

    /// Asks the guest to have `size` of memory, of which it then plugs in or
    /// out what it can.
    pub(crate) fn request_memory(&self, size: Size) -> Result<Memory, Error> {
        let (memory, hotplug) = self.hotplug_memory()?;
        let (boot, max) = (self.vm.memory, hotplug.max);
        let refuse = |why| Err(Error::Invalid(anyhow!("{size} of memory: {why}")));
        if size.0 < boot.0 || size.0 > max.0 {
            return refuse(format!("this VM can have from {boot} to {max}"));
        }
        let more = size.0 - boot.0;
        let block = Size(memory.block_size());
        if !more.is_multiple_of(block.0) {
            return refuse(format!("it must be a multiple of {block} more than {boot}"));
        }
        memory.request(more).map_err(anyhow::Error::from)?;
        self.memory()
    }

    fn hotplug_memory(&self) -> Result<(&HotplugMemory, &MemoryHotplug), Error> {
        let memory = self.hotplug_memory.as_deref();
        (memory.zip(self.vm.memory_hotplug.as_ref()))
            .ok_or_else(|| Error::Invalid(anyhow!("this VM has no --memory-hotplug")))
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
