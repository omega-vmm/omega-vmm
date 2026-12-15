use crate::boot;
use crate::fabric::Fabric;
use crate::layout::{self, EXIT, PCI_CONFIG_IO, RESET, RESET_VALUE, S5, SLEEP_CONTROL};
use crate::topology::Topology;
use anyhow::{Context, Result, anyhow};
use kvm_bindings::{
    KVM_MAX_CPUID_ENTRIES, KVM_PIT_SPEAKER_DUMMY, kvm_msi, kvm_pit_config,
    kvm_userspace_memory_region,
};
use kvm_ioctls::{IoEventAddress, Kvm, NoDatamatch, VcpuExit, VcpuFd, VmFd};
use log::{debug, warn};
use std::sync::{Arc, mpsc};
use std::thread;
use vm_memory::{GuestMemoryBackend, GuestMemoryMmap, GuestMemoryRegion};
use vmm_pci::{Access, IoEvents, Irq, dma};

const TSS: usize = 0xfffb_d000;
const SLP_EN: u8 = 1 << 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Exit {
    PowerOff,
    Reset,
    /// The guest wrote a status to the exit register.
    Status(u8),
}

impl Exit {
    /// What omega-vmm exits with: a reset is a failure, since omega-vmm does not reboot.
    pub(crate) const fn status(self) -> u8 {
        match self {
            Self::PowerOff => 0,
            Self::Reset => 1,
            Self::Status(n) => n,
        }
    }
}

#[derive(Debug)]
pub(crate) struct Vm {
    kvm: Kvm,
    fd: Arc<VmFd>,
    pub mem: GuestMemoryMmap,
}

impl Vm {
    pub(crate) fn new(size: u64) -> Result<Self> {
        let kvm = Kvm::new().map_err(|e| match e.errno() {
            libc::ENOENT => anyhow!("no /dev/kvm: is KVM enabled?"),
            libc::EACCES => anyhow!("no access to /dev/kvm: add yourself to the kvm group"),
            _ => anyhow!("opening /dev/kvm: {e}"),
        })?;
        let vm = kvm.create_vm()?;
        vm.set_tss_address(TSS)?;
        vm.create_irq_chip()?;
        vm.create_pit2(kvm_pit_config {
            flags: KVM_PIT_SPEAKER_DUMMY,
            ..Default::default()
        })?;

        let mem = dma::ram(&layout::ram(size))?;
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
            kvm,
            fd: Arc::new(vm),
            mem,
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

    /// Runs the vCPUs until the guest powers off or resets. Each one's KVM
    /// ID is its APIC ID; vCPU 0, the boot CPU, starts at `entry`.
    pub(crate) fn run(
        &self,
        topology: &Topology,
        entry: u64,
        fabric: &Arc<Fabric>,
    ) -> Result<Exit> {
        let (tx, rx) = mpsc::channel();
        let supported = self.kvm.get_supported_cpuid(KVM_MAX_CPUID_ENTRIES)?;
        for n in 0..topology.count() {
            let vcpu = self.fd.create_vcpu(topology.apic_id(n).into())?;
            let mut cpuid = supported.clone();
            topology.set_cpuid(&mut cpuid, n)?;
            vcpu.set_cpuid2(&cpuid)?;
            if n == 0 {
                boot::setup_boot_cpu(&vcpu, entry)?;
            }
            let (tx, fabric) = (tx.clone(), Arc::clone(fabric));
            thread::Builder::new()
                .name(format!("vcpu{n}"))
                .spawn(move || {
                    let exit = run_vcpu(vcpu, &fabric);
                    drop(tx.send(exit));
                })?;
        }
        rx.recv()?
    }
}

fn run_vcpu(mut vcpu: VcpuFd, fabric: &Fabric) -> Result<Exit> {
    loop {
        match vcpu.run() {
            Ok(VcpuExit::IoIn(port, data)) if PCI_CONFIG_IO.contains(&port) => {
                fabric.pio(port, Access::Read(data));
            }
            Ok(VcpuExit::IoIn(_, data)) => data.fill(0xff),
            Ok(VcpuExit::IoOut(port, data)) if PCI_CONFIG_IO.contains(&port) => {
                fabric.pio(port, Access::Write(data));
            }
            Ok(VcpuExit::IoOut(SLEEP_CONTROL, &[v])) if v & SLP_EN != 0 && v >> 2 & 7 == S5 => {
                return Ok(Exit::PowerOff);
            }
            Ok(VcpuExit::IoOut(RESET, &[RESET_VALUE]) | VcpuExit::Shutdown) => {
                return Ok(Exit::Reset);
            }
            Ok(VcpuExit::IoOut(EXIT, &[status])) => return Ok(Exit::Status(status)),
            Ok(VcpuExit::IoOut(port, data)) => debug!("unhandled out {port:#x} {data:x?}"),
            Ok(VcpuExit::MmioRead(addr, data)) => {
                fabric.mmio(addr, Access::Read(data));
            }
            Ok(VcpuExit::MmioWrite(addr, data)) => {
                fabric.mmio(addr, Access::Write(data));
            }
            Ok(exit) => warn!("unhandled vCPU exit {exit:?}"),
            Err(e) if e.errno() == libc::EINTR || e.errno() == libc::EAGAIN => {}
            Err(e) => return Err(e).context("KVM_RUN"),
        }
    }
}
