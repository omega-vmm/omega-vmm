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
#[cfg(target_os = "linux")]
use virtio_device::VhostUser;
use virtio_device::{Blk, BlkConfig, Endpoints, Net, Rng, VirtioDevice, VirtioPci, Vsock};
use vm_config::{Mac, Wire};
use vm_memory::{GuestMemoryBackend, GuestMemoryMmap, GuestMemoryRegion};
use vtd::RemappingUnit;

/// Why a vhost-user device cannot be below a root port with `iommu=on`.
pub(crate) const NO_IOMMU: &str = "a virtio-fs device below it would bypass the IOMMU: \
                                   put that below a root port without iommu=on";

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

    /// Makes `dev`, with everything below it, for the root bus if `kind` is
    /// `Integrated` and for a port if it is `Endpoint`: some can only be one.
    pub(crate) fn build(
        &self,
        dev: &vm_config::Device,
        kind: PortType,
    ) -> Result<Node<vm_config::Device>> {
        Ok(match dev {
            vm_config::Device::RootPort(rp) => {
                ensure!(
                    kind == PortType::Integrated,
                    "root port {}: a root port cannot go in a port",
                    rp.id
                );
                ensure!(!(rp.iommu && dev.bypasses_iommu()), "{dev}: {NO_IOMMU}");
                let mut port = Port::root(&rp.id, self.slots(1), self.msi_sender.clone(), rp.iommu);
                if let Some(dev) = &rp.device {
                    self.fill(&mut port, dev)?;
                }
                port.into()
            }
            vm_config::Device::Switch(s) => {
                ensure!(
                    kind == PortType::Endpoint,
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
                    kind == PortType::Endpoint,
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
            #[cfg(target_os = "linux")]
            vm_config::Device::Fs(f) => {
                let fs = VhostUser::fs(&f.socket, f.tag.as_str(), f.queues, &self.mem)?;
                self.virtio(Box::new(fs), kind)?
            }
            #[cfg(not(target_os = "linux"))]
            vm_config::Device::VfioUser(_)
            | vm_config::Device::Vfio(_)
            | vm_config::Device::Fs(_) => {
                return Err(anyhow!("{dev}: {}", crate::host::NO_VFIO));
            }
            vm_config::Device::Net(n) => {
                let mac = n.mac.unwrap_or_else(Mac::random);
                let net = match &n.wire {
                    Wire::Tap(tap) => Net::open_tap(tap, mac.0, usize::from(n.queues.get()))?,
                    Wire::Socket(path) => Net::connect(path, mac.0)?,
                };
                self.virtio(Box::new(net), kind)?
            }
            vm_config::Device::Disk(d) => {
                let blk = BlkConfig {
                    path: d.path.clone(),
                    readonly: d.readonly,
                    direct: d.direct,
                    queues: d.queues.map_or(self.disk_queues, NonZeroU8::get),
                    serial: d.serial.clone().unwrap_or_default(),
                };
                self.virtio(Box::new(Blk::new(blk)?), kind)?
            }
            vm_config::Device::Rng(_) => self.virtio(Box::new(Rng::new()?), kind)?,
            vm_config::Device::Vsock(v) => {
                let vsock = Vsock::new(v.cid, v.socket.clone())?;
                self.virtio(Box::new(vsock), kind)?
            }
        })
    }

    /// Makes `dev` and puts it in `port`, before the guest boots or the
    /// port is itself plugged in.
    fn fill(&self, port: &mut Port<vm_config::Device>, dev: &vm_config::Device) -> Result<()> {
        port.insert(self.build(dev, PortType::Endpoint)?, dev.with_empty_ports());
        Ok(())
    }

    /// `dev` as a PCI function.
    pub(crate) fn virtio(
        &self,
        dev: Box<dyn VirtioDevice>,
        kind: PortType,
    ) -> Result<Node<vm_config::Device>> {
        let pci = VirtioPci::new(dev, kind, &self.mem, self.msi_sender.clone(), self.seccomp)?;
        Ok(Box::new(pci).into())
    }

    /// A virtio-iommu for bus 0, and the endpoints it is to translate.
    pub(crate) fn virtio_iommu(&self) -> Result<(Node<vm_config::Device>, Arc<Endpoints>)> {
        let endpoints = Endpoints::new(self.msi.clone(), mappings_max(&self.mem));
        let endpoints = Arc::new(endpoints);
        let dev = Box::new(virtio_device::Iommu::new(Arc::clone(&endpoints)));
        Ok((self.virtio(dev, PortType::Integrated)?, endpoints))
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
