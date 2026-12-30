use crate::irqs::Irqs;
use crate::{DmaBuf, Vfio};
use log::warn;
use pci::config_space::{ConfigSpace, PciId, copy_lanes, lanes};
use pci::dma::{BarMemory, Requester};
use pci::{Access, MsiSender};
use pci_spec::{self as spec, pcie};
use std::io;
use std::sync::Arc;
use vm_memory::GuestMemoryMmap;

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Bar {
    pub size: u64,
    pub flags: u32,
    pub base: Option<u64>,
}

/// What of a function's BARs others' DMA can be given.
#[derive(Debug, Default)]
struct Shared {
    /// Each with its BAR.
    dma_bufs: Vec<(usize, DmaBuf)>,
    /// The Power Management capability.
    pm: Option<u16>,
    /// Each register that resets the function, and the bit that does.
    flr: Vec<(u16, u32)>,
    /// In D3hot, where a function has no memory.
    asleep: bool,
    /// As `BarMemory` has it.
    epoch: u64,
}

/// Power Management Control/Status, and its Power State: D3hot is 3.
const PMCSR: u16 = 4;
const POWER_STATE: u32 = 3;
/// Advanced Features Control: Initiate FLR.
const AF_CONTROL: u16 = 4;
const AF_INITIATE_FLR: u32 = 1;

impl Shared {
    fn new(dev: &mut dyn Vfio, bars: &[Bar; 6]) -> Self {
        let of = |i| dev.dma_bufs(i as u32).into_iter().map(move |b| (i, b));
        let dma_bufs: Vec<_> = (0..bars.len())
            .filter(|&i| bars[i].size != 0)
            .flat_map(of)
            .collect();
        let mut cap = |id| spec::find_cap(|reg| dev.config_u32(reg), id);
        let pcie = cap(spec::CAP_PCIE).map(|at| (at + pcie::DEVCTL, pcie::INITIATE_FLR));
        let af = cap(spec::CAP_AF).map(|at| (at + AF_CONTROL, AF_INITIATE_FLR));
        Self {
            dma_bufs,
            pm: cap(spec::CAP_PM),
            flr: pcie.into_iter().chain(af).collect(),
            asleep: false,
            epoch: 0,
        }
    }

    /// Follows software's write of the bytes of `value` in `mask` at `reg`:
    /// after a reset, or D3hot, the kernel has revoked the dma-bufs.
    fn config_write(&mut self, reg: u16, value: u32, mask: u32) {
        if self
            .flr
            .iter()
            .any(|&(at, bit)| at == reg && value & mask & bit != 0)
        {
            self.epoch += 1;
        }
        if self.pm.is_some_and(|at| at + PMCSR == reg) && mask & POWER_STATE != 0 {
            let was = self.asleep;
            self.asleep = value & POWER_STATE == POWER_STATE;
            self.epoch += u64::from(was != self.asleep);
        }
    }
}

/// One PCI function: a PF, or one VF of it.
#[derive(Debug)]
pub(super) struct Function {
    pub(super) dev: Box<dyn Vfio>,
    pub(super) dma: Arc<Requester>,
    vf: bool,
    pub(super) bars: [Bar; 6],
    shared: Shared,
    /// The VMM's own registers: the BARs, and from 0x100 any extended
    /// capabilities the VMM adds.
    pub(super) shadow: ConfigSpace,
    command: u32,
    /// A VF's Memory Space Enable, which its PF's SR-IOV control sets.
    vf_mem: bool,
    irqs: Irqs,
}

impl Function {
    pub(super) fn new(
        mut dev: Box<dyn Vfio>,
        vf: bool,
        msi_sender: &MsiSender,
        ram: &GuestMemoryMmap,
    ) -> io::Result<Self> {
        let dma = Arc::new(Requester::new(ram.clone(), Some(dev.mapper()))?);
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
            let reg = spec::BAR0 + 4 * i as u16;
            let flags = d.config_u32(reg) & 0xf;
            if upper_half || size == 0 || flags & spec::BAR_IO != 0 {
                continue;
            }
            let size = size.next_power_of_two().max(16);
            bars[i] = Bar {
                size,
                flags,
                base: None,
            };
            shadow.bar(reg, size, flags);
        }
        let irqs = Irqs::new(d, msi_sender);
        let shared = Shared::new(d, &bars);
        Ok(Self {
            dev,
            dma,
            vf,
            bars,
            shared,
            shadow,
            command: 0,
            vf_mem: false,
            irqs,
        })
    }

    pub(super) fn reset(&mut self) {
        self.irqs.reset(self.dev.as_mut());
        if let Err(e) = self.dev.reset() {
            warn!("reset: {e}");
        }
        self.shadow.reset();
        self.command = 0;
        self.vf_mem = false;
        self.shared.asleep = false;
        self.shared.epoch += 1;
        self.place_bars();
    }

    pub(super) fn config_request(&mut self, off: u16, access: Access<'_>) {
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
            _ => self.irqs.config_u32(reg, self.dev.config_u32(reg)),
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
                let was = self.command;
                self.command = self.command & !mask | value & mask;
                // Counted, for memory may be off and on again before anyone looks.
                self.shared.epoch += u64::from((was ^ self.command) & spec::CMD_MEM != 0);
                self.place_bars();
            }
            _ => {}
        }
        self.dev.config_write(off, data);
        let (value, mask) = lanes(off, data);
        self.irqs.config_write(self.dev.as_mut(), reg, value, mask);
        self.shared.config_write(reg, value, mask);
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

    /// Appends what others' DMA can be given of the BARs, where they are.
    pub(super) fn bar_memory(&self, out: &mut Vec<BarMemory>) {
        if self.shared.asleep {
            return;
        }
        out.extend(self.shared.dma_bufs.iter().filter_map(|(bar, b)| {
            Some(BarMemory {
                gpa: self.bars[*bar].base? + b.range.start,
                len: b.range.end - b.range.start,
                dma_buf: Arc::clone(&b.file),
                epoch: self.shared.epoch,
            })
        }));
    }

    fn decode(&self, addr: u64, len: usize) -> Option<(usize, u64)> {
        self.bars.iter().enumerate().find_map(|(i, b)| {
            let off = addr.checked_sub(b.base?)?;
            (off + len as u64 <= b.size).then_some((i, off))
        })
    }

    pub(super) fn memory_request(&mut self, addr: u64, mut access: Access<'_>) -> bool {
        let Some((bar, off)) = self.decode(addr, access.size()) else {
            return false;
        };
        if self.irqs.bar_access(bar, off, access.reborrow()) {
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
