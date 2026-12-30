use crate::vcpu::Vcpu;
use crate::{Metrics, run};
use anyhow::{Result, ensure};
use guest_ram::HotplugBlocks;
use machine::{Bus, Line, PlatformDevice, StopReason, hotplug_region, mmio64};
use pci::dma::Ram;
use pci::{Doorbells, MsiSender};
use seccomp::Seccomp;
use std::ops::Range;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender};
use vm_memory::{GuestAddress, GuestMemoryMmap};

type Topology<V> = <<V as Vm>::Arch as machine::Arch>::Topology;
type Firmware<V> = <<V as Vm>::Arch as machine::Arch>::Firmware;

/// What stops the VM: whatever sends first.
pub type Exits = (Sender<Result<StopReason>>, Receiver<Result<StopReason>>);

/// A VM, its interrupt controller and its memory.
pub trait Vm: Sized {
    type Arch: machine::Arch;
    type Vcpu: Vcpu;

    /// With `size` bytes of RAM and room for `hotplug` more to be plugged in,
    /// `shared` if a device's `dma::Mapper` is to map it. With `nested` the
    /// guest can run guests of its own; without a say, that is up to the
    /// hypervisor.
    fn new(
        size: u64,
        hotplug: u64,
        shared: bool,
        nested: Option<bool>,
        topology: Topology<Self>,
    ) -> Result<Self>;

    fn memory(&self) -> &Memory;

    /// How firmware describes the VM, where that is the hypervisor's to say.
    fn firmware(&self) -> Firmware<Self>;

    /// Delivers MSIs.
    fn msi_sender(&self) -> MsiSender;

    /// Interrupt `irq`, for a device to raise.
    fn line(&self, irq: u32) -> Result<Line>;

    /// What the vCPUs reach of `Memory::hotplug`, which the VM must have.
    fn hotplug_blocks(&self) -> Arc<dyn HotplugBlocks>;

    /// Doorbells, which a vCPU's write of any width signals before any lock
    /// of the devices.
    fn doorbells(&self) -> Arc<dyn Doorbells>;

    /// What the hypervisor leaves to the VMM of the devices that are its own.
    fn devices(&self) -> Vec<PlatformDevice> {
        Vec::new()
    }

    /// What makes each vCPU, once for each start of the VM. vCPU 0, the boot
    /// CPU, starts at `entry`.
    fn vcpus(&self, entry: u64) -> Result<Vec<Seed<Self>>>;

    /// Runs the vCPUs until one fails or something sends on `exits`, and
    /// stops them. The boot CPU starts at `entry`.
    fn run(
        &self,
        entry: u64,
        bus: &Arc<Bus>,
        exits: &Exits,
        seccomp: Seccomp,
        metrics: Option<&Metrics>,
    ) -> Result<StopReason> {
        let seeds = self.vcpus(entry)?;
        run::run::<Self::Vcpu>(seeds, bus, exits, seccomp, metrics)
    }

    /// Resets all but the RAM, once the vCPUs have stopped and the devices
    /// are reset, which takes their doorbells away, and memory is unplugged.
    fn reset(&self) -> Result<()>;
}

type Seed<V> = <<V as Vm>::Vcpu as Vcpu>::Seed;

/// The guest's RAM, and the window of 64-bit MMIO above it.
#[derive(Debug)]
pub struct Memory {
    /// What the guest boots with.
    pub ram: GuestMemoryMmap,
    /// That, and what is plugged in.
    pub dma: Ram,
    pub hotplug: Option<Hotplug>,
    pub mmio64: Range<u64>,
}

/// Where memory can be plugged in, in blocks.
#[derive(Clone, Debug)]
pub struct Hotplug {
    pub region: Range<u64>,
    pub block_size: u64,
}

impl Hotplug {
    /// Of 2 MiB, or for a large region, no more than this.
    ///
    /// 2 MiB is of whole pages on any host, a huge page on most, and what
    /// Linux with 4 KiB pages takes in and out at a time at the least. Each
    /// block is a memory slot of KVM's, of which there are 32764, and a
    /// mapping of this process's for each device of the host's that is
    /// passed through, of which Linux allows 65530.
    const BLOCKS_MAX: u64 = 8192;
    const BLOCK_SIZE_MIN: u64 = 2 << 20;

    fn new(region: Range<u64>) -> Self {
        let len = region.end - region.start;
        let least = len.div_ceil(Self::BLOCKS_MAX).next_power_of_two();
        let block_size = least.max(Self::BLOCK_SIZE_MIN);
        Self { region, block_size }
    }
}

impl Memory {
    /// `size` bytes, with `hotplug` and `shared` as in `Vm::new`, where the
    /// guest's physical addresses have `bits`.
    pub(crate) fn new<A: machine::Arch>(
        size: u64,
        hotplug: u64,
        shared: bool,
        bits: u32,
    ) -> Result<Self> {
        // SAFETY: it reads no memory of ours.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.cast_unsigned();
        ensure!(
            size.is_multiple_of(page),
            "{size} bytes of memory: it must be a multiple of the host's {} KiB pages",
            page >> 10
        );
        let mmio64 = mmio64(bits);
        let mut ranges = A::ram(size);
        let hotplug = (hotplug > 0).then(|| Hotplug::new(hotplug_region(&ranges, hotplug)));
        ranges.extend(hotplug.iter().map(|h| h.region.clone()));
        ensure!(
            ranges.iter().all(|r| r.end <= mmio64.start),
            "the VM's memory does not fit below its devices', at {} GiB",
            mmio64.start >> 30
        );
        let all = if shared {
            guest_ram::shared(&ranges)?
        } else {
            guest_ram::private(&ranges)?
        };
        let (ram, dma) = if let Some(Hotplug { region, block_size }) = &hotplug {
            let len = region.end - region.start;
            let (ram, _) = all.remove_region(GuestAddress(region.start), len)?;
            (ram, Ram::with_hotplug(all, region.clone(), *block_size))
        } else {
            (all.clone(), all.into())
        };
        Ok(Self {
            ram,
            dma,
            hotplug,
            mmio64,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use machine::X86_64;
    use vm_memory::{GuestMemoryBackend, GuestMemoryRegion};

    const GIB: u64 = 1 << 30;

    #[test]
    fn memory_to_plug_in_is_no_ram_yet() {
        let memory = Memory::new::<X86_64>(GIB, 7 * GIB, false, 40).unwrap();
        let ranges = |m: &GuestMemoryMmap| -> Vec<_> {
            m.iter().map(|r| (r.start_addr().0, r.len())).collect()
        };
        assert_eq!(ranges(&memory.ram), [(0, GIB)]);
        assert_eq!(ranges(memory.dma.all()), [(0, GIB), (4 * GIB, 7 * GIB)]);
        assert_eq!(memory.dma.plugged(), 0);
        let e = Memory::new::<X86_64>(GIB, 509 * GIB, false, 40).unwrap_err();
        assert!(e.to_string().contains("does not fit"), "{e}");
    }

    #[test]
    fn memory_is_whole_pages() {
        for size in [1_000_000, GIB + 512] {
            let e = Memory::new::<X86_64>(size, 0, false, 40).unwrap_err();
            assert!(e.to_string().contains("must be a multiple"), "{e}");
        }
    }

    #[test]
    fn blocks_grow_with_the_region() {
        let size = |len| Hotplug::new(4 * GIB..4 * GIB + len).block_size >> 20;
        assert_eq!(
            [GIB, 16 * GIB, 17 * GIB, 1024 * GIB].map(size),
            [2, 2, 4, 128]
        );
    }
}
