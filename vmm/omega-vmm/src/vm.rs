use crate::boot;
use crate::layout;
use crate::topology::Topology;
use anyhow::{Context, Result, anyhow, bail, ensure};
use kvm_bindings::{
    CpuId, KVM_MAX_CPUID_ENTRIES, KVM_PIT_SPEAKER_DUMMY, kvm_msi, kvm_pit_config,
    kvm_userspace_memory_region,
};
use kvm_ioctls::{IoEventAddress, Kvm, NoDatamatch, VcpuExit, VcpuFd, VmFd};
use log::{debug, warn};
use std::ops::Range;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender};
use std::thread;
use vm_device::bus::{MmioAddress, PioAddress};
use vm_device::device_manager::{IoManager, MmioManager, PioManager};
use vm_memory::{GuestMemoryBackend, GuestMemoryMmap, GuestMemoryRegion};
use vmm_pci::{IoEvents, Irq, dma};
use vmm_seccomp::{Seccomp, Thread};
use vmm_sys_util::eventfd::EventFd;

const TSS_ADDRESS: usize = 0xfffb_d000;

/// Why the VM stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Exit {
    Shutdown,
    Reset,
    /// By the user: a signal, or Ctrl-A x.
    Stopped,
}

#[derive(Debug)]
pub(crate) struct Vm {
    fd: Arc<VmFd>,
    /// What KVM can offer a vCPU.
    cpuid: CpuId,
    pub mem: GuestMemoryMmap,
    pub mmio64: Range<u64>,
}

impl Vm {
    pub(crate) fn new(size: u64) -> Result<Self> {
        let kvm = Kvm::new().map_err(|e| match e.errno() {
            libc::ENOENT => anyhow!("no /dev/kvm: is KVM enabled?"),
            libc::EACCES => anyhow!("no access to /dev/kvm: add yourself to the kvm group"),
            _ => anyhow!("opening /dev/kvm: {e}"),
        })?;
        let cpuid = kvm.get_supported_cpuid(KVM_MAX_CPUID_ENTRIES)?;
        let address_sizes = (cpuid.as_slice().iter())
            .find(|e| e.function == 0x8000_0008)
            .context("KVM does not say how wide physical addresses are")?;
        let mmio64 = layout::mmio64(address_sizes.eax & 0xff);
        let ram = layout::ram(size);
        ensure!(
            ram.iter().all(|r| r.end <= mmio64.start),
            "the VM's memory does not fit below its devices', at {} GiB",
            mmio64.start >> 30
        );
        let vm = kvm.create_vm()?;
        vm.set_tss_address(TSS_ADDRESS)?;
        vm.create_irq_chip()?;
        vm.create_pit2(kvm_pit_config {
            flags: KVM_PIT_SPEAKER_DUMMY,
            ..Default::default()
        })?;

        let mem = dma::ram(&ram)?;
        for (slot, r) in mem.iter().enumerate() {
            let region = kvm_userspace_memory_region {
                slot: slot as u32,
                flags: 0,
                guest_phys_addr: r.start_addr().0,
                memory_size: r.len(),
                userspace_addr: r.as_ptr() as u64,
            };
            // SAFETY: the mapping lives in `mem`, which outlives the VM.
            unsafe { vm.set_user_memory_region(region)? };
        }
        Ok(Self {
            fd: Arc::new(vm),
            cpuid,
            mem,
            mmio64,
        })
    }

    pub(crate) fn irq(&self) -> Irq {
        let vm = Arc::clone(&self.fd);
        Irq::new(move |addr, data| {
            let msi = kvm_msi {
                address_lo: addr as u32,
                address_hi: (addr >> 32) as u32,
                data,
                ..Default::default()
            };
            if let Err(e) = vm.signal_msi(msi) {
                warn!("MSI {addr:#x} {data:#x}: {e}");
            }
        })
    }

    /// Doorbells as KVM ioeventfds: a write of any width to one signals
    /// its eventfd without leaving the kernel.
    pub(crate) fn io_events(&self) -> IoEvents {
        let vm = Arc::clone(&self.fd);
        IoEvents::new(move |d, on| {
            let addr = IoEventAddress::Mmio(d.addr);
            let result = if on {
                vm.register_ioevent(&d.fd, &addr, NoDatamatch)
            } else {
                vm.unregister_ioevent(&d.fd, &addr, NoDatamatch)
            };
            if let Err(e) = result {
                warn!("doorbell at {:#x}: {e}", d.addr);
            }
        })
    }

    /// Signals GSI `gsi` whenever `fd` is written.
    pub(crate) fn register_irqfd(&self, fd: &EventFd, gsi: u32) -> Result<()> {
        Ok(self.fd.register_irqfd(fd, gsi)?)
    }

    /// Runs the vCPUs until one fails or a device sends on `exit`. Each
    /// one's KVM ID is its APIC ID; vCPU 0, the boot CPU, starts at
    /// `entry`.
    pub(crate) fn run(
        &self,
        topology: &Topology,
        entry: u64,
        io: &Arc<IoManager>,
        exit: (Sender<Result<Exit>>, Receiver<Result<Exit>>),
        seccomp: Seccomp,
    ) -> Result<Exit> {
        let (tx, rx) = exit;
        let mut vcpus = Vec::new();
        for n in 0..topology.count() {
            let vcpu = self.fd.create_vcpu(topology.apic_id(n).into())?;
            let mut cpuid = self.cpuid.clone();
            topology.set_cpuid(&mut cpuid, n)?;
            vcpu.set_cpuid2(&cpuid)?;
            if n == 0 {
                boot::setup_boot_cpu(&vcpu, entry)?;
            }
            vcpus.push(vcpu);
        }
        seccomp.confine_process()?;
        for (n, vcpu) in vcpus.into_iter().enumerate() {
            let (tx, io) = (tx.clone(), Arc::clone(io));
            thread::Builder::new()
                .name(format!("vcpu{n}"))
                .spawn(move || drop(tx.send(run_vcpu(vcpu, &io, seccomp))))?;
        }
        rx.recv()?
    }
}

fn run_vcpu(mut vcpu: VcpuFd, io: &IoManager, seccomp: Seccomp) -> Result<Exit> {
    seccomp.confine(Thread::Vcpu)?;
    loop {
        match vcpu.run() {
            Ok(VcpuExit::IoIn(port, data)) => {
                if io.pio_read(PioAddress(port), data).is_err() {
                    data.fill(0xff);
                }
            }
            Ok(VcpuExit::IoOut(port, data)) => {
                if io.pio_write(PioAddress(port), data).is_err() {
                    debug!("unhandled out {port:#x} {data:x?}");
                }
            }
            Ok(VcpuExit::MmioRead(addr, data)) => {
                if io.mmio_read(MmioAddress(addr), data).is_err() {
                    data.fill(0xff);
                }
            }
            Ok(VcpuExit::MmioWrite(addr, data)) => {
                if io.mmio_write(MmioAddress(addr), data).is_err() {
                    debug!("unhandled write {addr:#x} {data:x?}");
                }
            }
            Ok(VcpuExit::Shutdown) => return Ok(Exit::Reset),
            Ok(exit) => bail!("unhandled vCPU exit {exit:?}"),
            Err(e) if e.errno() == libc::EINTR || e.errno() == libc::EAGAIN => {}
            Err(e) => return Err(e).context("KVM_RUN"),
        }
    }
}
