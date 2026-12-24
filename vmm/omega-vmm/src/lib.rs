//! A KVM VMM that boots Linux on a PCI Express hierarchy of devices on
//! links or over vfio-user, optionally behind a virtio-iommu or VT-d; `omega-vmm
//! --help` and `omega-remote --help` say how to use it.

mod acpi;
mod api;
mod boot;
mod device_manager;
mod devices;
mod layout;
mod numa;
mod signals;
mod terminal;
mod topology;
mod vm;

use anyhow::{Context, Result, ensure};
use device_manager::DeviceManager;
use devices::acpi::AcpiShutdownDevice;
use devices::serial::{SerialDevice, SerialInput};
use devices::vtd::Registers;
use layout::{ACPI_SHUTDOWN, COM1, COM1_IRQ, ECAM, MMIO32, PCI_CONFIG_IO, POWER_BUTTON_IRQ, VTD};
use log::{info, warn};
use std::fs::File;
use std::io::Write;
use std::ops::Range;
use std::path::Path;
use std::sync::{Arc, Mutex, mpsc};
use terminal::Stdin;
use topology::Topology;
use vm_device::device_manager::IoManager;
use vm_device::resources::Resource;
use vm_device::{DeviceMmio, DevicePio};
use vmm_api::config::{ConsoleOutput, Vm};
use vmm_seccomp::Seccomp;
use vmm_sys_util::eventfd::{EFD_NONBLOCK, EventFd};
use vmm_virtio::Console;

/// Where the guest's serial port and virtio console go.
#[derive(Debug)]
pub struct Consoles {
    pub serial: ConsoleOutput,
    pub console: ConsoleOutput,
}

/// Boots `config` and runs it until the guest or the user stops it; returns
/// the exit status for omega-vmm: 1 if the guest reset, else 0.
pub fn run(
    config: &Vm,
    consoles: &Consoles,
    api_socket: Option<&Path>,
    seccomp: Seccomp,
) -> Result<u8> {
    ensure!(
        !(consoles.serial == ConsoleOutput::Tty && consoles.console == ConsoleOutput::Tty),
        "only one of the serial port and the console can be on the terminal"
    );
    let exit = mpsc::channel();
    signals::stop_vm(exit.0.clone())?;
    let topology = Topology::new(config.cpus)?;
    let nodes = numa::nodes(config, &topology, &layout::ram(config.memory.0))?;
    let vm = vm::Vm::new(config.memory.0)?;
    let device_manager = DeviceManager::new(vm.irq(), vm.mem.clone(), vm.io_events(), seccomp);
    let mut io = IoManager::new();
    let mut input: Option<Box<dyn Write + Send>> = None;

    if let Some((out, tty)) = output(&consoles.serial)? {
        let irqfd = EventFd::new(EFD_NONBLOCK)?;
        vm.register_irqfd(&irqfd, COM1_IRQ)?;
        let serial = Arc::new(Mutex::new(SerialDevice::new(irqfd, out)?));
        let pio_device: Arc<dyn DevicePio + Send + Sync> =
            Arc::<Mutex<SerialDevice>>::clone(&serial);
        io.register_pio_resources(pio_device, &[pio(&COM1)])?;
        if tty {
            input = Some(Box::new(SerialInput(serial)));
        }
    }
    if let Some((out, tty)) = output(&consoles.console)? {
        let (console, pipe) = Console::new(out, tty)?;
        device_manager.add(Box::new(console))?;
        if let Some(pipe) = pipe {
            input = Some(Box::new(pipe));
        }
    }
    device_manager.boot(&config.pci, config.iommu)?;
    if let Some(path) = api_socket {
        let power_button = EventFd::new(EFD_NONBLOCK)?;
        vm.register_irqfd(&power_button, POWER_BUTTON_IRQ)?;
        let vmm = api::Vmm {
            device_manager: Arc::clone(&device_manager),
            vm: config.clone(),
            power_button,
        };
        api::serve(path, vmm)?;
    }

    let shutdown = Arc::new(Mutex::new(AcpiShutdownDevice::new(exit.0.clone())));
    io.register_pio_resources(shutdown, &[pio(&ACPI_SHUTDOWN)])?;
    let pio_device: Arc<dyn DevicePio + Send + Sync> = Arc::<DeviceManager>::clone(&device_manager);
    io.register_pio_resources(pio_device, &[pio(&PCI_CONFIG_IO)])?;
    let mmio_device: Arc<dyn DeviceMmio + Send + Sync> =
        Arc::<DeviceManager>::clone(&device_manager);
    io.register_mmio_resources(mmio_device, &[mmio(&ECAM), mmio(&MMIO32), mmio(&vm.mmio64)])?;
    if let Some(unit) = device_manager.remapping_unit() {
        io.register_mmio_resources(Arc::new(Registers(unit)), &[mmio(&VTD)])?;
    }

    let platform = acpi::Platform {
        topology,
        numa: &nodes,
        host_bridges: device_manager.host_bridges(),
        mmio64: vm.mmio64.clone(),
        iommu: device_manager.iommu(),
    };
    let rsdp = acpi::write(&vm.mem, platform)?;
    let entry = boot::load(&vm.mem, config, rsdp)?;
    let stdin = input
        .map(|input| Stdin::start(input, exit.0.clone()))
        .transpose()?;
    let exit = vm.run(&topology, entry, &Arc::new(io), exit, seccomp);
    drop(stdin);
    device_manager.remove_devices();
    if let Some(path) = api_socket {
        drop(std::fs::remove_file(path));
    }
    match exit? {
        vm::Exit::Shutdown => {
            info!("the guest powered off");
            Ok(0)
        }
        vm::Exit::Stopped => {
            info!("stopped");
            Ok(0)
        }
        vm::Exit::Reset => {
            warn!("the guest reset; omega-vmm does not reboot");
            Ok(1)
        }
    }
}

/// The writer for `to`, and whether it is the terminal.
fn output(to: &ConsoleOutput) -> Result<Option<(Box<dyn Write + Send>, bool)>> {
    Ok(match to {
        ConsoleOutput::Tty => Some((Box::new(std::io::stdout()), true)),
        ConsoleOutput::File(path) => {
            let file = File::create(path).with_context(|| path.display().to_string())?;
            Some((Box::new(file), false))
        }
        ConsoleOutput::Off => None,
    })
}

const fn pio(ports: &Range<u16>) -> Resource {
    Resource::PioAddressRange {
        base: ports.start,
        size: ports.end - ports.start,
    }
}

const fn mmio(range: &Range<u64>) -> Resource {
    Resource::MmioAddressRange {
        base: range.start,
        size: range.end - range.start,
    }
}
