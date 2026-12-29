//! Hypervisor.framework on Apple silicon: each vCPU a thread, doorbells
//! looked up as vCPUs write them, and the framework's GIC, whose MSI frame
//! is a `GICv2m`.
//!
//! The framework has one VM in a process, and no statistics but the time
//! each vCPU ran, which only its own thread can ask for: there are none
//! from the hypervisor in the metrics.

mod ffi;
mod host;
mod lines;
mod power;
mod syndrome;
mod vcpu;

use super::{Exit, Exits, Failures, foremost};
use crate::arch::acpi::{Conduit, Firmware};
use crate::arch::layout::{self, FDT, GICD, GICR, MSI_FRAME, MSI_IRQS};
use crate::arch::mmio64;
use crate::arch::topology::Topology;
use crate::metrics::{Metrics, Running, Text};
use crate::vcpu_exits::{Device as Accessed, ExitDurations};
use anyhow::{Result, bail, ensure};
use event::eventfd::EventFd;
use ffi::{Return, check};
use lines::Lines;
use log::warn;
use power::{Power, Start};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use vcpu::{Ran, Vcpu};
use vm_device::device_manager::IoManager;
use vm_memory::{GuestMemoryBackend, GuestMemoryMmap, GuestMemoryRegion};
use vmm_api::config::{self, Device};
use vmm_pci::{IoEvents, Irq, dma};
use vmm_seccomp::Seccomp;

/// The first macOS whose framework has a GIC.
const MACOS: u32 = 15;

/// There are none.
#[derive(Debug)]
pub(crate) enum Statistics {}

impl Statistics {
    #[expect(clippy::unused_self, reason = "there is none to call it on")]
    pub(crate) const fn write(&self, _: &mut Text) {}
}

/// Refuses what this host cannot do for `vm`.
pub(crate) fn check_host(vm: &config::Vm, seccomp: Seccomp) -> Result<()> {
    ensure!(
        seccomp == Seccomp::Off,
        "--seccomp: macOS has no system call filters"
    );
    ensure!(
        !vm.shared_memory,
        "--shared-memory: vfio-user and VFIO devices need Linux"
    );
    if let Some(dev) = vm.pci.iter().find(|d| Device::maps_memory(d)) {
        bail!("{dev}: vfio-user and VFIO devices need Linux");
    }
    Ok(())
}

/// The doorbells, each by its address.
type Doorbells = Arc<RwLock<BTreeMap<u64, Arc<EventFd>>>>;

/// The process's VM, if it has one.
#[derive(Debug)]
struct Machine(bool);

#[derive(Debug)]
pub(crate) struct Vm {
    /// Made anew when the guest resets, as interrupts may still come.
    machine: Arc<RwLock<Machine>>,
    lines: Arc<Lines>,
    doorbells: Doorbells,
    bad_msis: Arc<Failures>,
    ipa_bits: u32,
    el2: bool,
    topology: Topology,
    pub mem: GuestMemoryMmap,
    pub mmio64: Range<u64>,
}

impl Vm {
    /// With `size` bytes of RAM, which nothing else can map. The guest has
    /// EL2 only if `nested`.
    pub(crate) fn new(
        size: u64,
        _shared: bool,
        nested: Option<bool>,
        topology: Topology,
    ) -> Result<Self> {
        let version = host::version()?;
        ensure!(
            version >= MACOS,
            "macOS {version}: guests need the interrupt controller of macOS {MACOS}"
        );
        host::raise_descriptor_limit()?;
        let vcpus = get(ffi::hv_vm_get_max_vcpu_count, "the most vCPUs")?;
        ensure!(
            u32::from(topology.count()) <= vcpus,
            "{} vCPUs: this Mac's VMs have up to {vcpus}",
            topology.count()
        );
        let el2 = nested == Some(true);
        ensure!(
            !el2 || get(ffi::hv_vm_config_get_el2_supported, "nested virtualization")?,
            "--nested on: this Mac has no nested virtualization, which takes an M3 or later"
        );
        let page = host::page_size()?;
        ensure!(
            size.is_multiple_of(page),
            "{size} bytes of memory: it must be a multiple of the host's {} KiB pages",
            page >> 10
        );
        let ipa_bits = get(
            ffi::hv_vm_config_get_max_ipa_size,
            "the guest's address size",
        )?;
        let mmio64 = mmio64(ipa_bits);
        let ram = layout::ram(size);
        ensure!(
            ram.iter().all(|r| r.end <= mmio64.start),
            "the VM's memory does not fit below its devices', at {} GiB",
            mmio64.start >> 30
        );
        let mem = dma::private_ram(&ram)?;
        let machine = Arc::new(RwLock::new(Machine(false)));
        let lines = Lines::new({
            let machine = Arc::clone(&machine);
            move |irq| {
                let machine = machine.read().unwrap();
                if machine.0 {
                    // SAFETY: it takes any number, and there is a VM.
                    let result = unsafe { ffi::hv_gic_set_spi(irq, true) };
                    if let Err(e) = check(result, "raising an interrupt") {
                        warn!("{e}");
                    }
                }
            }
        })?;
        let vm = Self {
            machine,
            lines,
            doorbells: Arc::default(),
            bad_msis: Arc::default(),
            ipa_bits,
            el2,
            topology,
            mem,
            mmio64,
        };
        vm.create(&mut vm.machine.write().unwrap())?;
        Ok(vm)
    }

    fn create(&self, machine: &mut Machine) -> Result<()> {
        let config = Config::new(ffi::hv_vm_config_create, "a VM's configuration")?;
        config.set(ffi::hv_vm_config_set_ipa_size, self.ipa_bits)?;
        if self.el2 {
            config.set(ffi::hv_vm_config_set_el2_enabled, true)?;
        }
        // SAFETY: the configuration is one of a VM's.
        let created = unsafe { ffi::hv_vm_create(config.0) };
        ensure!(
            created != ffi::DENIED,
            "macOS lets a program run VMs only if it is signed with the entitlement \
             com.apple.security.hypervisor: `make vmm` does so, or codesign -s - \
             --entitlements vmm/omega-vmm/omega-vmm.entitlements -f omega-vmm"
        );
        check(created, "creating the VM")?;
        machine.0 = true;

        let gic = Config::new(ffi::hv_gic_config_create, "a GIC's configuration")?;
        gic.set(ffi::hv_gic_config_set_distributor_base, GICD.start)?;
        gic.set(ffi::hv_gic_config_set_redistributor_base, GICR.start)?;
        gic.set(ffi::hv_gic_config_set_msi_region_base, MSI_FRAME.start)?;
        // SAFETY: the configuration is one of a GIC's.
        let set = unsafe {
            ffi::hv_gic_config_set_msi_interrupt_range(gic.0, MSI_IRQS.start, MSI_IRQS.len() as u32)
        };
        check(set, "the MSIs' interrupts")?;
        // SAFETY: as above.
        check(unsafe { ffi::hv_gic_create(gic.0) }, "creating the GIC")?;
        for r in self.mem.iter() {
            // SAFETY: the mapping is RAM's alone, and `drop` destroys the VM
            // before it goes.
            let mapped = unsafe {
                ffi::hv_vm_map(
                    r.as_ptr().cast(),
                    r.start_addr().0,
                    r.len() as usize,
                    ffi::MEMORY_RWX,
                )
            };
            check(mapped, "mapping the VM's memory")?;
        }
        Ok(())
    }

    /// Resets all but the RAM, by a new VM. Its vCPUs must have stopped.
    pub(crate) fn reset(&self) -> Result<()> {
        let mut machine = self.machine.write().unwrap();
        machine.destroy()?;
        self.create(&mut machine)
    }

    /// How firmware describes the VM, where that is the hypervisor's to say.
    pub(crate) const fn firmware(&self) -> Firmware {
        Firmware {
            conduit: if self.el2 { Conduit::Smc } else { Conduit::Hvc },
            // An Apple CPU has two.
            unified_l1: false,
        }
    }

    pub(crate) fn irq(&self) -> Irq {
        let (machine, bad) = (Arc::clone(&self.machine), Arc::clone(&self.bad_msis));
        Irq::new(move |addr, data| {
            let machine = machine.read().unwrap();
            if machine.0 {
                // SAFETY: it takes any message, and there is a VM.
                let result = unsafe { ffi::hv_gic_send_msi(addr, data) };
                if let Err(e) = check(result, "sending it") {
                    bad.log(format_args!("MSI {addr:#x} {data:#x}: {e}"));
                }
            }
        })
    }

    /// The framework's devices are all its own.
    #[expect(
        clippy::unnecessary_wraps,
        clippy::unused_self,
        reason = "another hypervisor has some for the VMM"
    )]
    pub(crate) const fn register(&self, _: &mut IoManager) -> Result<()> {
        Ok(())
    }

    /// Doorbells that a vCPU's write signals before any lock of the devices.
    pub(crate) fn io_events(&self) -> IoEvents {
        let doorbells = Arc::clone(&self.doorbells);
        IoEvents::new(move |d, on| {
            let mut doorbells = doorbells.write().unwrap();
            if on {
                doorbells.insert(d.addr, Arc::clone(&d.fd));
            } else if doorbells
                .get(&d.addr)
                .is_some_and(|fd| Arc::ptr_eq(fd, &d.fd))
            {
                doorbells.remove(&d.addr);
            }
        })
    }

    /// Signals interrupt `irq`, an edge, whenever `line` is written.
    pub(crate) fn register_irqfd(&self, line: &EventFd, irq: u32) -> Result<()> {
        self.lines.add(line, irq)
    }

    /// Runs the vCPUs until one fails or a device sends on `exit`, and stops
    /// them. vCPU 0, the boot CPU, starts at `entry`.
    pub(crate) fn run(
        &self,
        entry: u64,
        io: &Arc<IoManager>,
        (tx, rx): &Exits,
        _: Seccomp,
        metrics: Option<&Metrics>,
    ) -> Result<Exit> {
        let count = self.topology.count();
        let shared = Arc::new(Shared {
            io: Arc::clone(io),
            doorbells: Arc::clone(&self.doorbells),
            power: Power::new(count),
            stop: AtomicBool::new(false),
            undefined: Mutex::default(),
        });
        let mut vcpus = Vcpus {
            shared: Arc::clone(&shared),
            threads: Vec::new(),
        };
        let mut exits = Vec::new();
        if metrics.is_some() {
            exits.resize_with(count.into(), Arc::<ExitDurations>::default);
        }
        for n in 0..count {
            let (tx, shared, el2) = (tx.clone(), Arc::clone(&shared), self.el2);
            let exits = exits.get(usize::from(n)).map(Arc::clone);
            let (made, id) = mpsc::channel();
            let run = move || {
                let exit = run_vcpu(n, el2, &made, &shared, exits.as_deref());
                if let Some(exit) = exit.transpose() {
                    drop(tx.send(exit));
                }
            };
            let thread = thread::Builder::new().name(format!("vcpu{n}")).spawn(run)?;
            vcpus.threads.push((thread, None));
            // One at a time, so that the GIC has them in order. One that
            // fails says why on `tx`.
            let Ok(id) = id.recv() else { break };
            vcpus.threads[usize::from(n)].1 = Some(id);
        }
        if let Some(metrics) = metrics {
            metrics.set(Some(Running {
                exits,
                hypervisor: Vec::new(),
            }));
        }
        let start = Start {
            entry,
            context: FDT.start,
        };
        if vcpus.threads.iter().all(|(_, id)| id.is_some()) {
            shared.power.on(0, start);
        }
        let exit = rx.recv()?;
        drop(vcpus);
        if let Some(metrics) = metrics {
            metrics.set(None);
        }
        foremost(exit, rx)
    }
}

impl Machine {
    fn destroy(&mut self) -> Result<()> {
        if self.0 {
            // SAFETY: the vCPUs are gone, and who else would use the VM
            // looks here first.
            check(unsafe { ffi::hv_vm_destroy() }, "destroying the VM")?;
            self.0 = false;
        }
        Ok(())
    }
}

impl Drop for Vm {
    fn drop(&mut self) {
        let destroyed = self.machine.write().unwrap().destroy();
        if let Err(e) = destroyed {
            warn!("{e}");
        }
    }
}

/// What the vCPUs' threads have in common.
struct Shared {
    io: Arc<IoManager>,
    doorbells: Doorbells,
    power: Power,
    stop: AtomicBool,
    /// The system registers the guest was told are undefined, read or
    /// written.
    undefined: Mutex<BTreeSet<(u16, bool)>>,
}

/// The vCPUs' threads, each with its vCPU's ID once it has one; stopped when
/// dropped.
struct Vcpus {
    shared: Arc<Shared>,
    threads: Vec<(JoinHandle<()>, Option<u64>)>,
}

impl Drop for Vcpus {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        self.shared.power.stop();
        for (thread, id) in &self.threads {
            // One that is not in the guest exits as it next enters; but one
            // that is gone, or fails, does not.
            while !thread.is_finished() {
                if let Some(id) = id {
                    // SAFETY: it reads the one ID, which may be of none.
                    unsafe { ffi::hv_vcpus_exit(ptr::from_ref(id), 1) };
                }
                thread::sleep(Duration::from_millis(1));
            }
        }
        for (thread, _) in self.threads.drain(..) {
            // A thread that panics aborts the VMM.
            drop(thread.join());
        }
    }
}

/// Makes vCPU `n`, sends its ID and runs it until it stops the VM; None if
/// told to stop. Times each access it exits for, given `exits`.
fn run_vcpu(
    n: u8,
    el2: bool,
    made: &Sender<u64>,
    shared: &Shared,
    exits: Option<&ExitDurations>,
) -> Result<Option<Exit>> {
    let mut vcpu = Vcpu::new(n, el2)?;
    made.send(vcpu.id())?;
    while let Some(start) = shared.power.wait(n) {
        vcpu.start(start)?;
        loop {
            let exit = vcpu.run()?;
            if shared.stop.load(Ordering::Relaxed) {
                return Ok(None);
            }
            let started = exits.map(|exits| (exits, Instant::now()));
            let ran = vcpu.handle(&exit, shared)?;
            match ran {
                Ran::Access(device, access) => {
                    if let Some((exits, started)) = started {
                        exits.record(device, access, started.elapsed());
                    }
                }
                Ran::Canceled | Ran::Nothing => {}
                Ran::Off => break,
                Ran::Stop(exit) => return Ok(Some(exit)),
            }
        }
    }
    Ok(None)
}

impl Shared {
    fn write(&self, addr: u64, data: &[u8]) -> Accessed {
        let doorbells = self.doorbells.read().unwrap();
        if let Some(fd) = doorbells.get(&addr) {
            // It fails only when it has more to say than it can count.
            drop(fd.write(1));
            return Accessed::at_address(addr, true);
        }
        drop(doorbells);
        super::mmio_write(&self.io, addr, data)
    }

    fn read(&self, addr: u64, data: &mut [u8]) -> Accessed {
        super::mmio_read(&self.io, addr, data)
    }
}

/// A configuration object of the framework's, freed when dropped.
struct Config(ffi::Config);

impl Config {
    fn new(create: unsafe extern "C" fn() -> ffi::Config, what: &str) -> Result<Self> {
        // SAFETY: it returns an object of ours, or null.
        let config = unsafe { create() };
        ensure!(!config.is_null(), "no {what}");
        Ok(Self(config))
    }

    fn set<T>(&self, set: unsafe extern "C" fn(ffi::Config, T) -> Return, value: T) -> Result<()> {
        // SAFETY: the framework checks the value, and an object that is not
        // of the function's kind.
        check(unsafe { set(self.0, value) }, "configuring the VM")
    }
}

impl Drop for Config {
    fn drop(&mut self) {
        // SAFETY: it is ours, and not used again.
        unsafe { ffi::os_release(self.0) };
    }
}

/// What `get` writes.
fn get<T: Default>(get: unsafe extern "C" fn(*mut T) -> Return, what: &str) -> Result<T> {
    let mut value = T::default();
    // SAFETY: each such function writes the one value.
    check(unsafe { get(&raw mut value) }, what)?;
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arch::layout::{COM1_IRQ, POWER_BUTTON_IRQ};

    #[test]
    fn the_framework_has_our_interrupts() {
        let (mut base, mut count) = (0, 0);
        // SAFETY: it writes the two numbers.
        let got = unsafe { ffi::hv_gic_get_spi_interrupt_range(&raw mut base, &raw mut count) };
        check(got, "the range of SPIs").unwrap();
        let spis = base..base + count;
        for irq in [COM1_IRQ, POWER_BUTTON_IRQ] {
            assert!(spis.contains(&irq) && !MSI_IRQS.contains(&irq));
        }
        assert!(spis.contains(&MSI_IRQS.start) && MSI_IRQS.end <= spis.end);
    }
}
