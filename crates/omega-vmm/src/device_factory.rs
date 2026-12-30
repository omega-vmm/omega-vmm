//! Devices as the VM's configuration describes them, made.

#[cfg(target_os = "linux")]
mod vfio;

use crate::fabric::Fabric;
use anyhow::{Context, Result, anyhow, ensure};
use machine::Map;
use pci::MsiSender;
use pci::config_space::PortType;
use pci::dma::mappings_max;
use pci_fabric::Node;
use pci_fabric::port::Port;
use pci_fabric::routing::Current;
use pci_fabric::switch::Switch;
use pcie_link_device::{Event, LinkDevice};
use seccomp::Seccomp;
use std::num::NonZeroU8;
use std::ops::RangeInclusive;
use std::sync::Arc;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::mpsc::Sender;
use virtio_device::{Blk, BlkConfig, Endpoints, Net, Rng, VirtioDevice, VirtioPci, Vsock};
use vm_config::{Mac, Wire};
use vm_memory::{GuestMemoryBackend, GuestMemoryMmap, GuestMemoryRegion};
use vtd::RemappingUnit;

/// Where a device goes, which some kinds of device can only be one of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Placement {
    RootBus,
    Port,
}

/// Makes the devices of a VM, for its fabric.
#[derive(Debug)]
pub(crate) struct DeviceFactory {
    msi_sender: MsiSender,
    mem: GuestMemoryMmap,
    /// Where a memory write is an MSI.
    msi: RangeInclusive<u64>,
    /// The address of a VT-d remapping unit's registers, where there may be
    /// one.
    vtd: Option<u64>,
    /// The next slot number.
    slots: AtomicU16,
    /// How requests from the devices on links route.
    routing: Arc<Current>,
    /// What devices on links signal: one may be gone without being
    /// unplugged, have an error, or a port blocked its request.
    events: Sender<Event>,
    /// For the devices' workers.
    seccomp: Seccomp,
    /// Of a disk whose configuration does not say.
    disk_queues: u8,
}

impl DeviceFactory {
    /// For `fabric`, in a machine of `map` with RAM `mem`.
    pub(crate) fn new(
        fabric: &Arc<Fabric>,
        map: &Map,
        msi_sender: MsiSender,
        mem: GuestMemoryMmap,
        seccomp: Seccomp,
        disk_queues: u8,
    ) -> Self {
        Self {
            msi_sender,
            mem,
            msi: map.msi.clone(),
            vtd: map.vtd.as_ref().map(|registers| registers.start),
            slots: AtomicU16::new(1),
            routing: Arc::clone(fabric.routing()),
            events: fabric.watch_links(),
            seccomp,
            disk_queues,
        }
    }

    /// Makes `dev`, with everything below it.
    pub(crate) fn build(
        &self,
        dev: &vm_config::Device,
        placement: Placement,
    ) -> Result<Node<vm_config::Device>> {
        Ok(match dev {
            vm_config::Device::RootPort(rp) => {
                ensure!(
                    placement == Placement::RootBus,
                    "root port {}: a root port cannot go in a port",
                    rp.id
                );
                let mut port = Port::root(&rp.id, self.slots(1), self.msi_sender.clone(), rp.iommu);
                if let Some(dev) = &rp.device {
                    self.fill(&mut port, dev)?;
                }
                port.into()
            }
            vm_config::Device::Switch(s) => {
                ensure!(
                    placement == Placement::Port,
                    "switch {}: a switch goes in a port",
                    s.id
                );
                let n = u8::try_from(s.ports.len())
                    .ok()
                    .filter(|n| (1..=32).contains(n))
                    .ok_or_else(|| anyhow!("switch {} needs 1 to 32 ports", s.id))?;
                let mut switch = Switch::new(&s.id, n, self.slots(n.into()), &self.msi_sender);
                for (i, dev) in s.ports.iter().enumerate() {
                    if let Some(dev) = dev {
                        let port = switch.port_mut(&vm_config::port_id(&s.id, i));
                        self.fill(port.expect("one of its own"), dev)?;
                    }
                }
                switch.into()
            }
            vm_config::Device::PcieLink(l) => {
                ensure!(
                    placement == Placement::Port,
                    "PCIe link {}: a link goes in a port",
                    l.addr
                );
                let events = self.events.clone();
                let events = Box::new(move |e| drop(events.send(e)));
                LinkDevice::connect(
                    l.addr.clone(),
                    self.msi_sender.clone(),
                    &self.mem,
                    self.msi.clone(),
                    Arc::clone(&self.routing),
                    events,
                )?
                .into()
            }
            #[cfg(target_os = "linux")]
            vm_config::Device::VfioUser(v) => {
                Box::new(vfio::over_socket(dev, v, &self.msi_sender, &self.mem)?).into()
            }
            #[cfg(target_os = "linux")]
            vm_config::Device::Vfio(v) => {
                Box::new(vfio::on_host(dev, v, &self.msi_sender, &self.mem)?).into()
            }
            #[cfg(not(target_os = "linux"))]
            vm_config::Device::VfioUser(_) | vm_config::Device::Vfio(_) => {
                return Err(anyhow!("{dev}: {}", crate::host::NO_VFIO));
            }
            vm_config::Device::Net(n) => {
                let mac = n.mac.unwrap_or_else(Mac::random);
                let net = match &n.wire {
                    Wire::Tap(tap) => Net::open_tap(tap, mac.0, usize::from(n.queues.get()))?,
                    Wire::Socket(path) => Net::connect(path, mac.0)?,
                };
                self.virtio(Box::new(net), placement)?
            }
            vm_config::Device::Disk(d) => {
                let blk = BlkConfig {
                    path: d.path.clone(),
                    readonly: d.readonly,
                    direct: d.direct,
                    queues: d.queues.map_or(self.disk_queues, NonZeroU8::get),
                    serial: d.serial.clone().unwrap_or_default(),
                };
                self.virtio(Box::new(Blk::new(blk)?), placement)?
            }
            vm_config::Device::Rng(_) => self.virtio(Box::new(Rng::new()?), placement)?,
            vm_config::Device::Vsock(v) => {
                let vsock = Vsock::new(v.cid, v.socket.clone())?;
                self.virtio(Box::new(vsock), placement)?
            }
        })
    }

    /// Makes `dev` and puts it in `port`, before the guest boots or the
    /// port is itself plugged in.
    fn fill(&self, port: &mut Port<vm_config::Device>, dev: &vm_config::Device) -> Result<()> {
        port.insert(self.build(dev, Placement::Port)?, dev.with_empty_ports());
        Ok(())
    }

    /// `dev` as a PCI function.
    pub(crate) fn virtio(
        &self,
        dev: Box<dyn VirtioDevice>,
        placement: Placement,
    ) -> Result<Node<vm_config::Device>> {
        let kind = match placement {
            Placement::RootBus => PortType::Integrated,
            Placement::Port => PortType::Endpoint,
        };
        let pci = VirtioPci::new(dev, kind, &self.mem, self.msi_sender.clone(), self.seccomp)?;
        Ok(Box::new(pci).into())
    }

    /// A virtio-iommu for bus 0, and the endpoints it is to translate.
    pub(crate) fn virtio_iommu(&self) -> Result<(Node<vm_config::Device>, Arc<Endpoints>)> {
        let endpoints = Endpoints::new(self.msi.clone(), mappings_max(&self.mem));
        let endpoints = Arc::new(endpoints);
        let dev = Box::new(virtio_device::Iommu::new(Arc::clone(&endpoints)));
        Ok((self.virtio(dev, Placement::RootBus)?, endpoints))
    }

    /// A VT-d remapping unit, and where its registers are.
    pub(crate) fn remapping_unit(&self) -> Result<(u64, Arc<RemappingUnit>)> {
        let at = self.vtd.context("no place for VT-d")?;
        let (mem, msi_sender) = (self.mem.clone(), self.msi_sender.clone());
        let unit = RemappingUnit::new(mem, msi_sender, self.shares_memory());
        Ok((at, Arc::new(unit)))
    }

    /// Whether a device may map guest RAM.
    pub(crate) fn shares_memory(&self) -> bool {
        self.mem.iter().all(|r| r.file_offset().is_some())
    }

    fn slots(&self, n: u16) -> u16 {
        self.slots.fetch_add(n, Ordering::Relaxed)
    }
}
