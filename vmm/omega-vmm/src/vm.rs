use crate::boot;
use crate::kvm_stats::KvmStats;
use crate::layout;
use crate::metrics::{Metrics, Running};
use crate::topology::Topology;
use crate::vcpu_exits::{Access, Device, ExitDurations};
use anyhow::{Context, Result, anyhow, bail, ensure};
use kvm_bindings::{
    CpuId, KVM_MAX_CPUID_ENTRIES, KVM_PIT_SPEAKER_DUMMY, kvm_msi, kvm_pit_config,
    kvm_userspace_memory_region,
};
use kvm_ioctls::{IoEventAddress, Kvm, NoDatamatch, VcpuExit, VcpuFd, VmFd};
use log::{debug, warn};
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::{Duration, Instant};
use vm_device::bus::{MmioAddress, PioAddress};
use vm_device::device_manager::{IoManager, MmioManager, PioManager};
use vm_memory::{GuestMemoryBackend, GuestMemoryMmap, GuestMemoryRegion};
use vmm_pci::{IoEvents, Irq, dma};
use vmm_seccomp::{Seccomp, Thread};
use vmm_sys_util::eventfd::EventFd;
use vmm_sys_util::signal::{Killable, SIGRTMIN};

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
    kvm: Kvm,
    /// Replaced when the guest resets.
    fd: Arc<RwLock<VmFd>>,
    /// Those registered, each with its GSI.
    irqfds: Vec<(EventFd, u32)>,
    /// What KVM can offer a vCPU.
    cpuid: CpuId,
    pub mem: GuestMemoryMmap,
    pub mmio64: Range<u64>,
}

impl Vm {
    /// With `size` bytes of RAM, `shared` if a device's `dma::Mapper` is to
    /// map it.
    pub(crate) fn new(size: u64, shared: bool) -> Result<Self> {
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
        let mem = if shared {
            dma::ram(&ram)?
        } else {
            dma::private_ram(&ram)?
        };
        let fd = create(&kvm, &mem)?;
        Ok(Self {
            kvm,
            fd: Arc::new(RwLock::new(fd)),
            irqfds: Vec::new(),
            cpuid,
            mem,
            mmio64,
        })
    }

    /// Resets all but the RAM: what KVM keeps for a VM is more than it lets
    /// be set back, so the RAM goes to a new one. The guest's doorbells must
    /// be unregistered, as resetting its devices does.
    pub(crate) fn reset(&self) -> Result<()> {
        let new = create(&self.kvm, &self.mem)?;
        let mut fd = self.fd.write().unwrap();
        for (irqfd, gsi) in &self.irqfds {
            // Linux 6.17 lets an eventfd be the irqfd of one VM only.
            fd.unregister_irqfd(irqfd, *gsi)?;
            new.register_irqfd(irqfd, *gsi)?;
        }
        *fd = new;
        drop(fd);
        Ok(())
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
            let result = vm.read().unwrap().signal_msi(msi);
            if let Err(e) = result {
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
            let vm = vm.read().unwrap();
            let result = if on {
                vm.register_ioevent(&d.fd, &addr, NoDatamatch)
            } else {
                vm.unregister_ioevent(&d.fd, &addr, NoDatamatch)
            };
            drop(vm);
            if let Err(e) = result {
                warn!("doorbell at {:#x}: {e}", d.addr);
            }
        })
    }

    /// Signals GSI `gsi` whenever `fd` is written.
    pub(crate) fn register_irqfd(&mut self, irqfd: &EventFd, gsi: u32) -> Result<()> {
        self.fd.read().unwrap().register_irqfd(irqfd, gsi)?;
        self.irqfds.push((irqfd.try_clone()?, gsi));
        Ok(())
    }

    /// Runs the vCPUs until one fails or a device sends on `exit`, and stops
    /// them. Each one's KVM ID is its APIC ID; vCPU 0, the boot CPU, starts
    /// at `entry`.
    pub(crate) fn run(
        &self,
        topology: &Topology,
        entry: u64,
        io: &Arc<IoManager>,
        (tx, rx): &(Sender<Result<Exit>>, Receiver<Result<Exit>>),
        seccomp: Seccomp,
        metrics: Option<&Metrics>,
    ) -> Result<Exit> {
        let mut vcpus = Vec::new();
        let fd = self.fd.read().unwrap();
        for n in 0..topology.count() {
            let vcpu = fd.create_vcpu(topology.apic_id(n).into())?;
            let mut cpuid = self.cpuid.clone();
            topology.set_cpuid(&mut cpuid, n)?;
            vcpu.set_cpuid2(&cpuid)?;
            if n == 0 {
                boot::setup_boot_cpu(&vcpu, entry)?;
            }
            vcpus.push(vcpu);
        }
        let mut exits = Vec::new();
        if let Some(metrics) = metrics {
            exits.resize_with(vcpus.len(), Arc::<ExitDurations>::default);
            metrics.set(Some(Running {
                exits: exits.clone(),
                kvm: kvm_stats(&fd, &vcpus),
            }));
        }
        drop(fd);
        let stop = Arc::new(AtomicBool::new(false));
        let mut threads = Vec::new();
        for (n, vcpu) in vcpus.into_iter().enumerate() {
            let (tx, io, stop) = (tx.clone(), Arc::clone(io), Arc::clone(&stop));
            let exits = exits.get(n).map(Arc::clone);
            let run = move || {
                let exit = run_vcpu(vcpu, &io, &stop, seccomp, exits.as_deref());
                if let Some(exit) = exit.transpose() {
                    drop(tx.send(exit));
                }
            };
            threads.push(thread::Builder::new().name(format!("vcpu{n}")).spawn(run)?);
        }
        let mut exit = rx.recv()?;
        stop.store(true, Ordering::Relaxed);
        for thread in &threads {
            // A signal is lost on a vCPU that is about to enter the guest.
            while !thread.is_finished() {
                thread.kill(SIGRTMIN())?;
                thread::sleep(Duration::from_millis(1));
            }
        }
        if let Some(metrics) = metrics {
            // KVM keeps a VM whose statistics are open.
            metrics.set(None);
        }
        // Others may have reset too, but a failure or the user goes first.
        while matches!(exit, Ok(Exit::Reset))
            && let Ok(other) = rx.try_recv()
        {
            exit = other;
        }
        exit
    }
}

/// Those of the VM and its vCPUs, or none before Linux 5.14.
fn kvm_stats(vm: &VmFd, vcpus: &[VcpuFd]) -> Vec<KvmStats> {
    [KvmStats::vm(vm), KvmStats::vcpus(vcpus)]
        .into_iter()
        .filter_map(|stats| stats.inspect_err(|e| warn!("KVM's statistics: {e}")).ok())
        .collect()
}

fn create(kvm: &Kvm, mem: &GuestMemoryMmap) -> Result<VmFd> {
    let vm = kvm.create_vm()?;
    vm.set_tss_address(TSS_ADDRESS)?;
    vm.create_irq_chip()?;
    vm.create_pit2(kvm_pit_config {
        flags: KVM_PIT_SPEAKER_DUMMY,
        ..Default::default()
    })?;
    for (slot, r) in mem.iter().enumerate() {
        let region = kvm_userspace_memory_region {
            slot: slot as u32,
            flags: 0,
            guest_phys_addr: r.start_addr().0,
            memory_size: r.len(),
            userspace_addr: r.as_ptr() as u64,
        };
        // SAFETY: the mapping lives in the `Vm`'s `mem`, which outlives this.
        unsafe { vm.set_user_memory_region(region)? };
    }
    Ok(vm)
}

/// Runs `vcpu` until it stops the VM; None if told to `stop`. Times each
/// access it exits for, given `exits`.
fn run_vcpu(
    mut vcpu: VcpuFd,
    io: &IoManager,
    stop: &AtomicBool,
    seccomp: Seccomp,
    exits: Option<&ExitDurations>,
) -> Result<Option<Exit>> {
    seccomp.confine(Thread::Vcpu)?;
    while !stop.load(Ordering::Relaxed) {
        let exit = vcpu.run();
        let started = exits.map(|exits| (exits, Instant::now()));
        let (device, access) = match exit {
            Ok(VcpuExit::IoIn(port, data)) => {
                let claimed = io.pio_read(PioAddress(port), data).is_ok();
                if !claimed {
                    data.fill(0xff);
                }
                (Device::at_port(port, claimed), Access::Read)
            }
            Ok(VcpuExit::IoOut(port, data)) => {
                let claimed = io.pio_write(PioAddress(port), data).is_ok();
                if !claimed {
                    debug!("unhandled out {port:#x} {data:x?}");
                }
                (Device::at_port(port, claimed), Access::Write)
            }
            Ok(VcpuExit::MmioRead(addr, data)) => {
                let claimed = io.mmio_read(MmioAddress(addr), data).is_ok();
                if !claimed {
                    data.fill(0xff);
                }
                (Device::at_address(addr, claimed), Access::Read)
            }
            Ok(VcpuExit::MmioWrite(addr, data)) => {
                let claimed = io.mmio_write(MmioAddress(addr), data).is_ok();
                if !claimed {
                    debug!("unhandled write {addr:#x} {data:x?}");
                }
                (Device::at_address(addr, claimed), Access::Write)
            }
            Ok(VcpuExit::Shutdown) => return Ok(Some(Exit::Reset)),
            Ok(exit) => bail!("unhandled vCPU exit {exit:?}"),
            Err(e) if e.errno() == libc::EINTR || e.errno() == libc::EAGAIN => continue,
            Err(e) => return Err(e).context("KVM_RUN"),
        };
        if let Some((exits, started)) = started {
            exits.record(device, access, started.elapsed());
        }
    }
    Ok(None)
}
