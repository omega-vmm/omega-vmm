//! KVM: each vCPU a thread, doorbells ioeventfds, and interrupts irqfds and
//! message signalled.

#[cfg(target_arch = "aarch64")]
mod aarch64;
mod stats;
#[cfg(target_arch = "x86_64")]
mod x86_64;

#[cfg(target_arch = "aarch64")]
use aarch64 as arch;
#[cfg(target_arch = "x86_64")]
use x86_64 as arch;

use super::vcpu::{self, Exit};
use super::{Failures, Memory};
use crate::prometheus::Statistics;
use crate::vcpu_exits::Access;
use anyhow::{Context, Result, anyhow};
use event::eventfd::{EFD_NONBLOCK, EventFd};
use kvm_bindings::kvm_userspace_memory_region;
use kvm_ioctls::{IoEventAddress, Kvm, NoDatamatch, VcpuExit, VcpuFd, VmFd};
use libc::c_int;
use log::{debug, warn};
use machine::{Bus, Line, PlatformDevice, Target};
use pci::{Doorbell, Doorbells, MsiSender};
use stats::KvmStats;
use std::io;
use std::sync::{Arc, Mutex, RwLock};
use std::thread::JoinHandle;
use vm_memory::{GuestMemoryBackend, GuestMemoryMmap, GuestMemoryRegion};
use vmm_sys_util::signal::{Killable, SIGRTMIN};

/// What KVM keeps of the VM, which a reset makes anew.
#[derive(Debug)]
struct Machine {
    fd: VmFd,
    vcpus: arch::Vcpus,
}

type Topology = <arch::Arch as machine::Arch>::Topology;
type Firmware = <arch::Arch as machine::Arch>::Firmware;

/// What an exit that not every architecture has comes to.
enum Handled {
    Exit(Exit),
    /// An exception, which this has the vCPU take.
    #[cfg_attr(
        target_arch = "x86_64",
        expect(dead_code, reason = "KVM decodes any access")
    )]
    Inject(fn(&VcpuFd) -> Result<()>),
}

/// A VM of KVM.
#[derive(Debug)]
pub(crate) struct Vm {
    kvm: Kvm,
    /// Replaced when the guest resets.
    machine: Arc<RwLock<Machine>>,
    /// The lines', each with its GSI.
    irqfds: Mutex<Vec<(Arc<EventFd>, u32)>>,
    bad_msis: Arc<Failures>,
    cpu: arch::Cpu,
    topology: Topology,
    memory: Memory,
}

impl super::Vm for Vm {
    type Arch = arch::Arch;
    type Vcpu = Vcpu;

    fn new(size: u64, shared: bool, nested: Option<bool>, topology: Topology) -> Result<Self> {
        interrupt_vcpus()?;
        let kvm = Kvm::new().map_err(|e| match e.errno() {
            libc::ENOENT => anyhow!("no /dev/kvm: is KVM enabled?"),
            libc::EACCES => anyhow!("no access to /dev/kvm: add yourself to the kvm group"),
            _ => anyhow!("opening /dev/kvm: {e}"),
        })?;
        let cpu = arch::Cpu::new(&kvm, nested)?;
        let memory = Memory::new::<arch::Arch>(size, shared, cpu.physical_address_bits()?)?;
        let machine = create(&kvm, &cpu, topology, &memory.ram)?;
        Ok(Self {
            kvm,
            machine: Arc::new(RwLock::new(machine)),
            irqfds: Mutex::default(),
            bad_msis: Arc::default(),
            cpu,
            topology,
            memory,
        })
    }

    fn memory(&self) -> &Memory {
        &self.memory
    }

    fn firmware(&self) -> Firmware {
        arch::firmware(&self.cpu, &self.machine.read().unwrap().vcpus)
    }

    fn msi_sender(&self) -> MsiSender {
        let (machine, bad) = (Arc::clone(&self.machine), Arc::clone(&self.bad_msis));
        MsiSender::new(move |addr, data| {
            let result = arch::signal_msi(&machine.read().unwrap().fd, addr, data);
            if let Err(e) = result {
                bad.log(format_args!("MSI {addr:#x} {data:#x}: {e}"));
            }
        })
    }

    fn devices(&self) -> Vec<PlatformDevice> {
        arch::devices(self.msi_sender())
    }

    fn doorbells(&self) -> Arc<dyn Doorbells> {
        Arc::new(IoEventFds {
            machine: Arc::clone(&self.machine),
            bad: Failures::default(),
        })
    }

    /// Interrupt `irq` as an irqfd, which a reset gives the new VM.
    fn line(&self, irq: u32) -> Result<Line> {
        let gsi = arch::gsi(irq);
        let irqfd = Arc::new(EventFd::new(EFD_NONBLOCK)?);
        (self.machine.read().unwrap().fd).register_irqfd(&irqfd, gsi)?;
        self.irqfds.lock().unwrap().push((Arc::clone(&irqfd), gsi));
        Ok(Line::new(move || {
            // It fails only when KVM has yet to take more than it can count.
            drop(irqfd.write(1));
        }))
    }

    fn vcpus(&self, entry: u64) -> Result<Vec<VcpuFd>> {
        let mut machine = self.machine.write().unwrap();
        let Machine { fd, vcpus } = &mut *machine;
        arch::start(fd, vcpus, &self.cpu, self.topology, entry)
    }

    /// None before Linux 5.14.
    fn statistics(&self, vcpus: &[VcpuFd]) -> Vec<Box<dyn Statistics>> {
        let vm = KvmStats::vm(&self.machine.read().unwrap().fd);
        let mut all = Vec::<Box<dyn Statistics>>::new();
        for stats in [vm, KvmStats::vcpus(vcpus)] {
            match stats {
                Ok(stats) => all.push(Box::new(stats)),
                Err(e) => warn!("KVM's statistics: {e}"),
            }
        }
        all
    }

    /// What KVM keeps for a VM is more than it lets be set back, so the RAM
    /// goes to a new one.
    fn reset(&self) -> Result<()> {
        let new = create(&self.kvm, &self.cpu, self.topology, &self.memory.ram)?;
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
}

/// Doorbells as ioeventfds: a write signals one without leaving the kernel.
#[derive(Debug)]
struct IoEventFds {
    machine: Arc<RwLock<Machine>>,
    bad: Failures,
}

impl IoEventFds {
    fn check(&self, doorbell: &Doorbell, result: Result<(), kvm_ioctls::Error>) {
        if let Err(e) = result {
            self.bad
                .log(format_args!("doorbell at {:#x}: {e}", doorbell.addr));
        }
    }
}

impl Doorbells for IoEventFds {
    fn register(&self, doorbell: &Doorbell) {
        let addr = IoEventAddress::Mmio(doorbell.addr);
        let machine = self.machine.read().unwrap();
        let result = machine
            .fd
            .register_ioevent(&doorbell.fd, &addr, NoDatamatch);
        drop(machine);
        self.check(doorbell, result);
    }

    fn unregister(&self, doorbell: &Doorbell) {
        let addr = IoEventAddress::Mmio(doorbell.addr);
        let machine = self.machine.read().unwrap();
        let result = machine
            .fd
            .unregister_ioevent(&doorbell.fd, &addr, NoDatamatch);
        drop(machine);
        self.check(doorbell, result);
    }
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
        // SAFETY: the mapping lives in the `Vm`'s `memory`, which outlives this.
        unsafe { vm.set_user_memory_region(region)? };
    }
    Ok(Machine { fd: vm, vcpus })
}

/// A vCPU, which KVM lets any thread make.
#[derive(Debug)]
pub(crate) struct Vcpu(VcpuFd);

impl vcpu::Vcpu for Vcpu {
    type Seed = VcpuFd;
    type Kicker = ();

    fn new(seed: VcpuFd) -> Result<Self> {
        Ok(Self(seed))
    }

    fn kicker(&self) {}

    fn run(&mut self, bus: &Bus, exited: impl FnOnce()) -> Result<Exit> {
        let exit = self.0.run();
        exited();
        Ok(match exit {
            Ok(VcpuExit::MmioRead(addr, data)) => Exit::Access(bus.read(addr, data), Access::Read),
            Ok(VcpuExit::MmioWrite(addr, data)) => {
                Exit::Access(bus.write(addr, data), Access::Write)
            }
            Ok(exit) => match arch::handle(exit, bus)? {
                Handled::Exit(exit) => exit,
                Handled::Inject(inject) => {
                    inject(&self.0)?;
                    Exit::Access(Target::NO_MEMORY, Access::Read)
                }
            },
            Err(e) if e.errno() == libc::EINTR || e.errno() == libc::EAGAIN => Exit::Nothing,
            Err(e) => return Err(e).context("KVM_RUN"),
        })
    }

    fn kick((): &(), thread: &JoinHandle<()>) {
        // As when the thread has just ended.
        if let Err(e) = thread.kill(SIGRTMIN()) {
            debug!("stopping a vCPU: {e}");
        }
    }
}
