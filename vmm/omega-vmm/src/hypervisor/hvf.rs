//! Hypervisor.framework on Apple silicon: each vCPU a thread, doorbells
//! looked up as vCPUs write them, and the framework's GIC, whose MSI frame
//! is a `GICv2m`.
//!
//! The framework has one VM in a process, and no statistics but the time
//! each vCPU ran, which only its own thread can ask for: there are none
//! from the hypervisor in the metrics.

mod ffi;
mod host;
mod power;
mod syndrome;
mod vcpu;

use super::{Failures, Memory};
use crate::devices::line::Line;
use anyhow::{Result, bail, ensure};
use event::eventfd::EventFd;
use ffi::{Return, check};
use log::warn;
use power::{Power, Start};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, RwLock};
use vcpu::{Seed, Shared, Vcpu};
use vm_memory::{GuestMemoryBackend, GuestMemoryRegion};
use vmm_api::config::{self, Device};
use vmm_machine::Topology as _;
use vmm_machine::aarch64::layout::{FDT, GICD, GICR, MSI_FRAME, MSI_IRQS};
use vmm_machine::aarch64::{Aarch64, Conduit, Firmware, Topology};
use vmm_pci::{IoEvents, Irq};
use vmm_seccomp::Seccomp;

/// The first macOS whose framework has a GIC.
const MACOS: u32 = 15;

/// The doorbells, each by its address.
type Doorbells = Arc<RwLock<BTreeMap<u64, Arc<EventFd>>>>;

/// The process's VM, if it has one.
#[derive(Debug)]
struct Machine(bool);

#[derive(Debug)]
pub(crate) struct Vm {
    /// Made anew when the guest resets, as interrupts may still come.
    machine: Arc<RwLock<Machine>>,
    doorbells: Doorbells,
    bad_msis: Arc<Failures>,
    ipa_bits: u32,
    el2: bool,
    topology: Topology,
    memory: Memory,
}

impl super::Vm for Vm {
    type Arch = Aarch64;
    type Vcpu = Vcpu;

    fn check_host(vm: &config::Vm, seccomp: Seccomp) -> Result<()> {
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

    fn new(size: u64, shared: bool, nested: Option<bool>, topology: Topology) -> Result<Self> {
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
        let memory = Memory::new::<Aarch64>(size, shared, ipa_bits)?;
        let vm = Self {
            machine: Arc::new(RwLock::new(Machine(false))),
            doorbells: Arc::default(),
            bad_msis: Arc::default(),
            ipa_bits,
            el2,
            topology,
            memory,
        };
        vm.create(&mut vm.machine.write().unwrap())?;
        Ok(vm)
    }

    fn memory(&self) -> &Memory {
        &self.memory
    }

    fn firmware(&self) -> Firmware {
        Firmware {
            conduit: if self.el2 { Conduit::Smc } else { Conduit::Hvc },
            // An Apple CPU has two.
            unified_l1: false,
        }
    }

    fn irq(&self) -> Irq {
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

    fn io_events(&self) -> IoEvents {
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

    /// Raising it waits only for a reset, during which there are no vCPUs.
    fn line(&self, irq: u32) -> Result<Line> {
        let machine = Arc::clone(&self.machine);
        Ok(Line::new(move || {
            let machine = machine.read().unwrap();
            if machine.0 {
                // SAFETY: it takes any number, and there is a VM.
                let result = unsafe { ffi::hv_gic_set_spi(irq, true) };
                if let Err(e) = check(result, "raising an interrupt") {
                    warn!("{e}");
                }
            }
        }))
    }

    fn vcpus(&self, entry: u64) -> Result<Vec<Seed>> {
        let start = Start {
            entry,
            context: FDT.start,
        };
        let count = self.topology.count();
        let shared = Arc::new(Shared {
            doorbells: Arc::clone(&self.doorbells),
            power: Power::new(count, start),
            undefined: Mutex::default(),
        });
        let seed = |n| Seed {
            n,
            el2: self.el2,
            shared: Arc::clone(&shared),
        };
        Ok((0..count).map(seed).collect())
    }

    fn reset(&self) -> Result<()> {
        let mut machine = self.machine.write().unwrap();
        machine.destroy()?;
        self.create(&mut machine)
    }
}

impl Vm {
    /// Makes the process's VM, which must have none.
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
        for r in self.memory.ram.iter() {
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
    use vmm_machine::aarch64::layout::{COM1_IRQ, POWER_BUTTON_IRQ};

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
