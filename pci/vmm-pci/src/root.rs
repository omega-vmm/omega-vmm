use super::config_space::ConfigSpace;
use super::port::Port;
use super::{Access, Bdf, Bus, Cfg, Device, Doorbell, HOST_BRIDGE};
use crate::dma::Requester;
use anyhow::{Result, ensure};
use std::ops::{Range, RangeInclusive};
use std::sync::Arc;
use vmm_api::config;
use vmm_api::config::Status;

/// Bus 0, the configuration mechanisms that reach every bus, and the
/// memory routing down from the CPU.
#[derive(Debug)]
pub struct RootComplex {
    bus: Bus,
    cf8: u32,
    ecam: Range<u64>,
}

impl RootComplex {
    /// The host bridge alone, with ECAM at `ecam`.
    pub fn new(ecam: Range<u64>) -> Self {
        let host = ConfigSpace::endpoint(HOST_BRIDGE, 0, 0);
        Self {
            bus: Bus(vec![Box::new(HostBridge(host))]),
            cf8: 0,
            ecam,
        }
    }

    /// Puts `dev` in the next device number on bus 0; returns its address.
    pub fn add(&mut self, dev: Box<dyn Device>) -> Result<Bdf> {
        let n = self.bus.0.len();
        ensure!(n < 32, "bus 0 is full");
        self.bus.0.push(dev);
        Ok(Bdf::new(0, n as u8, 0))
    }

    /// Numbers every bus, as firmware does before the OS boots.
    pub fn number_buses(&mut self) {
        self.bus.number_buses(0, 0);
    }

    fn cfg(&mut self, bdf: Bdf, reg: u16, access: Access<'_>) {
        let mut access = access.truncate(4 - usize::from(reg & 3));
        if !self.bus.cfg(0, bdf, reg, access.reborrow()) {
            access.unclaimed();
        }
    }

    /// A CPU memory access: ECAM, or memory below a root port.
    pub fn mmio(&mut self, addr: u64, mut access: Access<'_>) {
        if self.ecam.contains(&addr) {
            let off = addr - self.ecam.start;
            let bdf = Bdf::from_id((off >> 12) as u16);
            self.cfg(bdf, (off & 0xfff) as u16, access);
        } else if !self.bus.mem(addr, access.reborrow()) {
            access.unclaimed();
        }
    }

    /// Configuration Mechanism #1: `CONFIG_ADDRESS` at 0xcf8, `CONFIG_DATA` at
    /// 0xcfc.
    pub fn pio(&mut self, port: u16, access: Access<'_>) {
        let enabled = self.cf8 & 1 << 31 != 0;
        match (port, access) {
            (0xcf8, Access::Read(data)) if data.len() == 4 => {
                data.copy_from_slice(&self.cf8.to_le_bytes());
            }
            (0xcf8, Access::Write(data)) if data.len() == 4 => {
                self.cf8 = u32::from_le_bytes(data.try_into().unwrap());
            }
            (0xcfc..=0xcff, access) if enabled => {
                let bdf = Bdf::from_id((self.cf8 >> 8) as u16);
                let reg = (self.cf8 & 0xfc | self.cf8 >> 16 & 0xf00) as u16 | (port & 3);
                self.cfg(bdf, reg, access);
            }
            (_, access) => access.unclaimed(),
        }
    }

    pub fn port(&mut self, id: &str) -> Option<&mut Port> {
        self.bus.port(id)
    }

    /// Bus 0's devices, but for those the VMM adds itself.
    pub fn config(&self) -> Vec<config::Device> {
        self.bus.0.iter().filter_map(|d| d.config()).collect()
    }

    pub fn doorbells(&self) -> Vec<Doorbell> {
        let mut out = Vec::new();
        self.bus.doorbells(&mut out);
        out
    }

    /// The buses below each root port whose requests an IOMMU translates.
    pub fn iommu_buses(&self) -> Vec<RangeInclusive<u8>> {
        let ports = self.bus.0.iter().filter(|d| d.iommu());
        ports.filter_map(|d| d.buses()).collect()
    }

    /// The functions whose requests an IOMMU translates.
    pub fn translated(&self) -> Vec<(Bdf, Arc<Requester>)> {
        let mut out = Vec::new();
        for (n, d) in self.bus.0.iter().enumerate() {
            if d.iommu() {
                d.requesters(Bdf::new(0, n as u8, 0), &mut out);
            }
        }
        out
    }

    pub fn ports(&self) -> Vec<Status> {
        let mut out = Vec::new();
        self.bus.ports(Some(0), &mut out);
        out
    }
}

#[derive(Debug)]
struct HostBridge(ConfigSpace);

impl Device for HostBridge {
    fn cfg(&mut self, to: Cfg, off: u16, access: Access<'_>) -> bool {
        let ours = matches!(to, Cfg::Type0 { function: 0, .. });
        if ours {
            self.0.access(off, access);
        }
        ours
    }

    fn mem(&mut self, _: u64, _: Access<'_>) -> bool {
        false
    }
}
