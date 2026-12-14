//! Endpoints at the far end of a TLP link. Configuration and memory
//! requests go down it as a root port sends them, a DW at a time; the
//! device keeps its own BARs and MSI-X table, and its DMA and MSIs come
//! back up it.

use anyhow::Context;
use log::warn;
use pcie_link::tlp::{self, Completion, CplStatus, Request};
use pcie_link::{DownstreamPort, Host};
use std::ops::RangeInclusive;
use std::sync::Arc;
use std::time::Duration;
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};
use vmm_api::config::{self, Tlp};
use vmm_pci::dma::{self, Requester};
use vmm_pci::{Access, Bdf, Cfg, Device, Irq};

/// How long a device that is still starting has to listen.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub struct TlpDevice {
    config: Tlp,
    link: DownstreamPort,
    dma: Arc<Requester>,
}

/// What the device's requests reach: guest memory through its IOMMU
/// mappings, and the MSI window.
struct Upward {
    mem: dma::Memory,
    irq: Irq,
    msi: RangeInclusive<u64>,
}

impl Host for Upward {
    fn read(&mut self, _: Bdf, addr: u64, data: &mut [u8]) -> bool {
        self.mem.read_slice(data, GuestAddress(addr)).is_ok()
    }

    fn write(&mut self, _: Bdf, addr: u64, data: &[u8]) {
        if let Err(e) = self.mem.write_slice(data, GuestAddress(addr)) {
            warn!("DMA write of {} bytes at {addr:#x}: {e}", data.len());
        }
    }

    fn is_msi(&self, addr: u64) -> bool {
        self.msi.contains(&addr)
    }

    fn msi(&mut self, addr: u64, data: u32) {
        self.irq.msi(addr, data);
    }
}

impl TlpDevice {
    /// A write to `msi` is an interrupt.
    pub fn connect(
        config: Tlp,
        irq: Irq,
        ram: &GuestMemoryMmap,
        msi: RangeInclusive<u64>,
    ) -> anyhow::Result<Self> {
        let mem = dma::memory(ram);
        let dma = Arc::clone(mem.iommu());
        let up = Upward { mem, irq, msi };
        let link = DownstreamPort::connect(&config.addr, CONNECT_TIMEOUT, up)
            .with_context(|| config.addr.to_string())?;
        Ok(Self { config, link, dma })
    }

    /// The completion, if successful.
    fn request(&self, req: Request) -> Option<Completion> {
        match self.link.request(req) {
            Ok(cpl) if cpl.status == CplStatus::Success => Some(cpl),
            Ok(_) => None,
            Err(e) => {
                warn!("{}: {req}: {e}", self.config.addr);
                None
            }
        }
    }
}

impl Device for TlpDevice {
    fn cfg(&mut self, to: Cfg, off: u16, access: Access<'_>) -> bool {
        let Cfg::Type0 { bus, function } = to else {
            return false;
        };
        let bdf = Bdf {
            bus,
            devfn: function,
        };
        let (reg, at, n) = (off & !3, usize::from(off & 3), access.size());
        let be = tlp::byte_enables(at, n);
        match access {
            Access::Read(data) => {
                let Some(cpl) = self.request(Request::CfgRd { bdf, reg, be }) else {
                    return false;
                };
                let value = cpl.data.unwrap_or(!0).to_le_bytes();
                data.copy_from_slice(&value[at..at + n]);
                true
            }
            Access::Write(data) => {
                let mut value = [0; 4];
                value[at..at + n].copy_from_slice(data);
                let data = u32::from_le_bytes(value);
                self.request(Request::CfgWr { bdf, reg, be, data })
                    .is_some()
            }
        }
    }

    /// The port forwards only what is below it, and the device on its link
    /// takes it all: reads it does not claim complete as all ones.
    fn mem(&mut self, addr: u64, mut access: Access<'_>) -> bool {
        let mut done = 0;
        for (dw, at, n) in tlp::dws(addr, access.size()) {
            let be = tlp::byte_enables(at, n);
            let bytes = done..done + n;
            match &mut access {
                Access::Read(data) => {
                    let cpl = self.request(Request::MemRd { addr: dw, be });
                    let value = cpl.and_then(|c| c.data).unwrap_or(!0).to_le_bytes();
                    data[bytes].copy_from_slice(&value[at..at + n]);
                }
                Access::Write(data) => {
                    let mut value = [0; 4];
                    value[at..at + n].copy_from_slice(&data[bytes]);
                    let data = u32::from_le_bytes(value);
                    if let Err(e) = self.link.post(Request::MemWr { addr: dw, be, data }) {
                        warn!("{}: MWr {dw:#x}: {e}", self.config.addr);
                    }
                }
            }
            done += n;
        }
        true
    }

    fn reset(&mut self) {
        if let Err(e) = self.link.reset() {
            warn!("{}: reset: {e}", self.config.addr);
        }
    }

    fn config(&self) -> Option<config::Device> {
        Some(config::Device::Tlp(self.config.clone()))
    }

    fn requesters(&self, at: Bdf, out: &mut Vec<(Bdf, Arc<Requester>)>) {
        out.push((at, Arc::clone(&self.dma)));
    }
}

#[cfg(test)]
mod tests;
