use super::Vfio;
use super::irqs::Irqs;
use log::warn;
use pcie_spec as spec;
use std::sync::{Arc, Mutex};
use vm_memory::GuestMemoryMmap;
use vmm_pci::config_space::{ConfigSpace, PciId, copy_lanes, lanes};
use vmm_pci::dma::Requester;
use vmm_pci::msix::{Location, Msix};
use vmm_pci::{Access, Irq};

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Bar {
    pub size: u64,
    pub flags: u32,
    pub base: Option<u64>,
}

#[derive(Debug)]
struct MsixCap {
    cap: u16,
    state: Arc<Mutex<Msix>>,
    irqs: Option<Irqs>,
}

/// One PCI function: a PF, or one VF of it.
#[derive(Debug)]
pub(super) struct Function {
    pub(super) dev: Box<dyn Vfio>,
    pub(super) dma: Arc<Requester>,
    vf: bool,
    pub(super) bars: [Bar; 6],
    /// The VMM's own registers: the BARs, and from 0x100 any extended
    /// capabilities the VMM adds.
    pub(super) shadow: ConfigSpace,
    command: u32,
    /// A VF's Memory Space Enable, which its PF's SR-IOV control sets.
    vf_mem: bool,
    msix: Option<MsixCap>,
}

impl Function {
    pub(super) fn new(mut dev: Box<dyn Vfio>, vf: bool, irq: &Irq, ram: &GuestMemoryMmap) -> Self {
        let dma = Arc::new(Requester::new(ram.clone(), Some(dev.mapper())));
        let d = dev.as_mut();
        let (id, class) = (d.config_u32(spec::ID), d.config_u32(spec::CLASS));
        let pci = PciId {
            vendor: id as u16,
            device: (id >> 16) as u16,
            class: class >> 8,
            revision: class as u8,
        };
        let mut shadow = ConfigSpace::endpoint(pci, 0, 0);
        let mut bars = [Bar::default(); 6];
        for i in 0..bars.len() {
            let upper_half = i > 0 && bars[i - 1].flags & spec::BAR_64 != 0;
            let size = d.region_size(i as u32);
            if upper_half || size == 0 {
                continue;
            }
            let reg = spec::BAR0 + 4 * i as u16;
            let flags = d.config_u32(reg) & 0xf;
            let size = size.next_power_of_two().max(16);
            bars[i] = Bar {
                size,
                flags,
                base: None,
            };
            shadow.bar(reg, size, flags);
        }
        let msix = spec::find_cap(|reg| d.config_u32(reg), spec::CAP_MSIX).map(|cap| {
            let vectors = (d.config_u32(cap) >> 16 & 0x7ff) as u16 + 1;
            let table = Location::from_register(d.config_u32(cap + 4));
            let pba = Location::from_register(d.config_u32(cap + 8));
            MsixCap {
                cap,
                state: Arc::new(Mutex::new(Msix::new(vectors, table, pba, irq.clone()))),
                irqs: None,
            }
        });
        Self {
            dev,
            dma,
            vf,
            bars,
            shadow,
            command: 0,
            vf_mem: false,
            msix,
        }
    }

    pub(super) fn reset(&mut self) {
        if let Err(e) = self.dev.reset() {
            warn!("reset: {e}");
        }
        self.shadow.reset();
        self.command = 0;
        self.vf_mem = false;
        if let Some(m) = &mut self.msix {
            m.irqs = None;
            m.state.lock().unwrap().reset();
        }
        self.place_bars();
    }

    pub(super) fn cfg(&mut self, off: u16, access: Access<'_>) {
        match access {
            Access::Read(data) => copy_lanes(self.cfg_u32(off & !3), off, data),
            Access::Write(data) => self.cfg_write(off, data),
        }
    }

    fn cfg_u32(&mut self, reg: u16) -> u32 {
        match reg {
            spec::ID if self.vf => !0,
            spec::BAR0..=spec::BAR5 if self.vf => 0,
            spec::BAR0..=spec::BAR5 => self.shadow.u32(reg),
            spec::ROM => 0,
            spec::EXT_CAPS.. if self.shadow.has_ext_caps() => self.shadow.u32(reg),
            spec::COMMAND if self.vf => self.dev.config_u32(reg) & !spec::CMD_MEM,
            _ => self.dev.config_u32(reg),
        }
    }

    fn cfg_write(&mut self, off: u16, data: &[u8]) {
        let reg = off & !3;
        match reg {
            spec::ID | spec::ROM => return,
            spec::BAR0..=spec::BAR5 if self.vf => return,
            spec::BAR0..=spec::BAR5 => {
                self.shadow.write(off, data);
                self.place_bars();
            }
            spec::EXT_CAPS.. if self.shadow.has_ext_caps() => return self.shadow.write(off, data),
            spec::COMMAND if self.vf => {
                let mem = if self.vf_mem { spec::CMD_MEM } else { 0 };
                let value = lanes(off, data).0 & !spec::CMD_MEM | mem;
                let mut bytes = [0; 4];
                let bytes = &mut bytes[..data.len()];
                copy_lanes(value, off, bytes);
                return self.dev.config_write(off, bytes);
            }
            spec::COMMAND => {
                let (value, mask) = lanes(off, data);
                self.command = self.command & !mask | value & mask;
                self.place_bars();
            }
            _ => {}
        }
        self.dev.config_write(off, data);
        if self.msix.as_ref().is_some_and(|m| m.cap == reg) {
            self.sync_msix();
        }
    }

    /// PF BAR addresses as the shadow holds them, while memory decode is on.
    fn place_bars(&mut self) {
        let on = self.command & spec::CMD_MEM != 0;
        for (i, bar) in self.bars.iter_mut().enumerate() {
            let addr = self.shadow.bar_address(spec::BAR0 + 4 * i as u16);
            bar.base = (on && bar.size != 0 && addr != 0).then_some(addr);
        }
    }

    /// Places a VF's BARs at `bases` as its PF's SR-IOV capability says:
    /// `enabled` puts it in the hierarchy, `decode` turns its memory on.
    pub(super) fn place_vf(&mut self, enabled: bool, decode: bool, bases: [u64; 6]) {
        for (bar, base) in self.bars.iter_mut().zip(bases) {
            bar.base = (enabled && decode && bar.size != 0 && base != 0).then_some(base);
        }
        self.vf_mem = enabled && decode;
        if !enabled {
            return;
        }
        let dev = self.dev.as_mut();
        for (i, bar) in self.bars.iter().enumerate() {
            if let Some(base) = bar.base {
                let reg = spec::BAR0 + 4 * i as u16;
                dev.config_write(reg, &(base as u32).to_le_bytes());
            }
        }
        let command = dev.config_u32(spec::COMMAND);
        self.cfg_write(spec::COMMAND, &command.to_le_bytes()[..2]);
    }

    fn sync_msix(&mut self) {
        let Self { dev, msix, .. } = self;
        let Some(m) = msix else { return };
        let ctl = dev.config_u32(m.cap);
        let enable = ctl & spec::msix::ENABLE != 0;
        if enable != m.irqs.is_some() {
            m.irqs = None;
            let result = if enable {
                Irqs::start(dev.as_mut(), Arc::clone(&m.state)).map(|i| m.irqs = Some(i))
            } else {
                dev.set_msix(&[])
            };
            if let Err(e) = result {
                warn!("MSI-X: {e}");
            }
        }
        m.state.lock().unwrap().set_control(ctl);
    }

    fn decode(&self, addr: u64, len: usize) -> Option<(usize, u64)> {
        self.bars.iter().enumerate().find_map(|(i, b)| {
            let off = addr.checked_sub(b.base?)?;
            (off + len as u64 <= b.size).then_some((i, off))
        })
    }

    pub(super) fn mem(&mut self, addr: u64, mut access: Access<'_>) -> bool {
        let Some((bar, off)) = self.decode(addr, access.size()) else {
            return false;
        };
        if let Some(m) = &self.msix
            && m.state
                .lock()
                .unwrap()
                .bar_access(bar, off, access.reborrow())
        {
            return true;
        }
        let index = bar as u32;
        match access {
            Access::Read(data) => {
                if let Err(e) = self.dev.read(index, off, data) {
                    warn!("BAR{bar} read at {off:#x}: {e}");
                    data.fill(0xff);
                }
            }
            Access::Write(data) => {
                if let Err(e) = self.dev.write(index, off, data) {
                    warn!("BAR{bar} write at {off:#x}: {e}");
                }
            }
        }
        true
    }
}
