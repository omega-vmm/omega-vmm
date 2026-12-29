//! KVM: each vCPU a thread, doorbells ioeventfds, and interrupts irqfds and
//! message signalled.

#[cfg(target_arch = "aarch64")]
#[path = "kvm/aarch64.rs"]
mod arch;
#[cfg(target_arch = "x86_64")]
#[path = "kvm/x86_64.rs"]
mod arch;
mod stats;

pub(crate) use stats::KvmStats as Statistics;

use super::{Exit, Exits, Failures, foremost, mmio_read, mmio_write};
use crate::arch::acpi::Firmware;
use crate::arch::topology::Topology;
use crate::arch::{layout, mmio64};
use crate::devices::line::Line;
use crate::metrics::{Metrics, Running};
use crate::vcpu_exits::{Access, Device, ExitDurations};
use anyhow::{Context, Result, anyhow, ensure};
use event::eventfd::{EFD_NONBLOCK, EventFd};
use kvm_bindings::kvm_userspace_memory_region;
use kvm_ioctls::{IoEventAddress, Kvm, NoDatamatch, VcpuExit, VcpuFd, VmFd};
use libc::c_int;
use log::warn;
use std::io;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};
use vm_device::device_manager::IoManager;
use vm_memory::{GuestMemoryBackend, GuestMemoryMmap, GuestMemoryRegion};
use vmm_api::config;
use vmm_pci::{IoEvents, Irq};
use vmm_seccomp::{Seccomp, Thread};
use vmm_sys_util::signal::{Killable, SIGRTMIN};

/// Refuses what this host cannot do for `vm`: nothing it can say before it
/// is asked.
#[expect(clippy::unnecessary_wraps, reason = "another host can refuse")]
pub(crate) const fn check_host(_: &config::Vm, _: Seccomp) -> Result<()> {
    Ok(())
}

/// What KVM keeps of the VM, which a reset makes anew.
#[derive(Debug)]
struct Machine {
    fd: VmFd,
    vcpus: arch::Vcpus,
}

/// What an exit that not every architecture has comes to.
enum Handled {
    #[cfg_attr(
        target_arch = "aarch64",
        expect(dead_code, reason = "arm64 has no I/O ports")
    )]
    Access(Device, Access),
    /// An exception, which this has the vCPU take.
    #[cfg_attr(
        target_arch = "x86_64",
        expect(dead_code, reason = "KVM decodes any access")
    )]
    Inject(fn(&VcpuFd) -> Result<()>),
    Stop(Exit),
}

#[derive(Debug)]
pub(crate) struct Vm {
    kvm: Kvm,
    /// Replaced when the guest resets.
    machine: Arc<RwLock<Machine>>,
    /// The lines', each with its GSI.
    irqfds: Mutex<Vec<(Arc<EventFd>, u32)>>,
    bad_msis: Arc<Failures>,
    bad_doorbells: Arc<Failures>,
    cpu: arch::Cpu,
    topology: Topology,
    pub mem: GuestMemoryMmap,
    pub mmio64: Range<u64>,
}

impl Vm {
    /// With `size` bytes of RAM, `shared` if a device's `dma::Mapper` is to
    /// map it. With `nested` the guest can run KVM guests, which it otherwise
    /// can where the host allows it.
    pub(crate) fn new(
        size: u64,
        shared: bool,
        nested: Option<bool>,
        topology: Topology,
    ) -> Result<Self> {
        interrupt_vcpus()?;
        let kvm = Kvm::new().map_err(|e| match e.errno() {
            libc::ENOENT => anyhow!("no /dev/kvm: is KVM enabled?"),
            libc::EACCES => anyhow!("no access to /dev/kvm: add yourself to the kvm group"),
            _ => anyhow!("opening /dev/kvm: {e}"),
        })?;
        let cpu = arch::Cpu::new(&kvm, nested)?;
        let mmio64 = mmio64(cpu.physical_address_bits()?);
        let ram = layout::ram(size);
        ensure!(
            ram.iter().all(|r| r.end <= mmio64.start),
            "the VM's memory does not fit below its devices', at {} GiB",
            mmio64.start >> 30
        );
        let mem = if shared {
            guest_ram::shared(&ram)?
        } else {
            guest_ram::private(&ram)?
        };
        let machine = create(&kvm, &cpu, topology, &mem)?;
        Ok(Self {
            kvm,
            machine: Arc::new(RwLock::new(machine)),
            irqfds: Mutex::default(),
            bad_msis: Arc::default(),
            bad_doorbells: Arc::default(),
            cpu,
            topology,
            mem,
            mmio64,
        })
    }

    /// Resets all but the RAM: what KVM keeps for a VM is more than it lets
    /// be set back, so the RAM goes to a new one. The guest's doorbells must
    /// be unregistered, as resetting its devices does.
    pub(crate) fn reset(&self) -> Result<()> {
        let new = create(&self.kvm, &self.cpu, self.topology, &self.mem)?;
        let mut machine = self.machine.write().unwrap();
        for (irqfd, gsi) in &*self.irqfds.lock().unwrap() {
            // Linux 6.17 lets an eventfd be the irqfd of one VM only.
            machine.fd.unregister_irqfd(irqfd, *gsi)?;
            new.fd.register_irqfd(irqfd, *gsi)?;
        }
        *machine = new;
        drop(machine);
        Ok(())
    }

    /// How firmware describes the VM, where that is the hypervisor's to say.
    pub(crate) fn firmware(&self) -> Firmware {
        arch::firmware(&self.cpu, &self.machine.read().unwrap().vcpus)
    }

    pub(crate) fn irq(&self) -> Irq {
        let (machine, bad) = (Arc::clone(&self.machine), Arc::clone(&self.bad_msis));
        Irq::new(move |addr, data| {
            let result = arch::signal_msi(&machine.read().unwrap().fd, addr, data);
            if let Err(e) = result {
                bad.log(format_args!("MSI {addr:#x} {data:#x}: {e}"));
            }
        })
    }

    /// Has `io` reach the hypervisor's own devices.
    pub(crate) fn register(&self, io: &mut IoManager) -> Result<()> {
        arch::register(io, self.irq())
    }

    /// Doorbells as KVM ioeventfds: a write of any width to one signals
    /// its eventfd without leaving the kernel.
    pub(crate) fn io_events(&self) -> IoEvents {
        let (machine, bad) = (Arc::clone(&self.machine), Arc::clone(&self.bad_doorbells));
        IoEvents::new(move |d, on| {
            let addr = IoEventAddress::Mmio(d.addr);
            let machine = machine.read().unwrap();
            let result = if on {
                machine.fd.register_ioevent(&d.fd, &addr, NoDatamatch)
            } else {
                machine.fd.unregister_ioevent(&d.fd, &addr, NoDatamatch)
            };
            drop(machine);
            if let Err(e) = result {
                bad.log(format_args!("doorbell at {:#x}: {e}", d.addr));
            }
        })
    }

    /// Interrupt `irq` as an irqfd, which a reset gives the new VM.
    pub(crate) fn line(&self, irq: u32) -> Result<Line> {
        let gsi = arch::gsi(irq);
        let irqfd = Arc::new(EventFd::new(EFD_NONBLOCK)?);
        (self.machine.read().unwrap().fd).register_irqfd(&irqfd, gsi)?;
        self.irqfds.lock().unwrap().push((Arc::clone(&irqfd), gsi));
        Ok(Line::new(move || {
            // It fails only when KVM has yet to take more than it can count.
            drop(irqfd.write(1));
        }))
    }

    /// Runs the vCPUs until one fails or a device sends on `exit`, and stops
    /// them. vCPU 0, the boot CPU, starts at `entry`.
    pub(crate) fn run(
        &self,
        entry: u64,
        io: &Arc<IoManager>,
        (tx, rx): &Exits,
        seccomp: Seccomp,
        metrics: Option<&Metrics>,
    ) -> Result<Exit> {
        let mut machine = self.machine.write().unwrap();
        let Machine { fd, vcpus } = &mut *machine;
        let vcpus = arch::start(fd, vcpus, &self.cpu, self.topology, entry)?;
        let mut exits = Vec::new();
        if let Some(metrics) = metrics {
            exits.resize_with(vcpus.len(), Arc::<ExitDurations>::default);
            metrics.set(Some(Running {
                exits: exits.clone(),
                hypervisor: statistics(fd, &vcpus),
            }));
        }
        drop(machine);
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
        let exit = rx.recv()?;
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
        foremost(exit, rx)
    }
}

/// Those of the VM and its vCPUs, or none before Linux 5.14.
fn statistics(vm: &VmFd, vcpus: &[VcpuFd]) -> Vec<Statistics> {
    [Statistics::vm(vm), Statistics::vcpus(vcpus)]
        .into_iter()
        .filter_map(|stats| stats.inspect_err(|e| warn!("KVM's statistics: {e}")).ok())
        .collect()
}

/// Has the signal that stops a vCPU interrupt `KVM_RUN` and nothing else.
fn interrupt_vcpus() -> io::Result<()> {
    const extern "C" fn ignore(_: c_int) {}
    // SAFETY: the handler does nothing, so it is safe at any point; glibc
    // has system calls that can be restarted do so.
    match unsafe { libc::signal(SIGRTMIN(), ignore as *const () as libc::sighandler_t) } {
        libc::SIG_ERR => Err(io::Error::last_os_error()),
        _ => Ok(()),
    }
}

fn create(
    kvm: &Kvm,
    cpu: &arch::Cpu,
    topology: Topology,
    mem: &GuestMemoryMmap,
) -> Result<Machine> {
    let (vm, vcpus) = arch::create(kvm, cpu, topology)?;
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
    Ok(Machine { fd: vm, vcpus })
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
            Ok(VcpuExit::MmioRead(addr, data)) => (mmio_read(io, addr, data), Access::Read),
            Ok(VcpuExit::MmioWrite(addr, data)) => (mmio_write(io, addr, data), Access::Write),
            Ok(exit) => match arch::handle(exit, io)? {
                Handled::Access(device, access) => (device, access),
                Handled::Inject(inject) => {
                    inject(&vcpu)?;
                    (Device::NoMmio, Access::Read)
                }
                Handled::Stop(exit) => return Ok(Some(exit)),
            },
            Err(e) if e.errno() == libc::EINTR || e.errno() == libc::EAGAIN => continue,
            Err(e) => return Err(e).context("KVM_RUN"),
        };
        if let Some((exits, started)) = started {
            exits.record(device, access, started.elapsed());
        }
    }
    Ok(None)
}
