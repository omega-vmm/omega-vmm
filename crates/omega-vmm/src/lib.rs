//! A VMM that boots Linux, for x86-64 or arm64 on KVM and for arm64 on macOS's
//! Hypervisor.framework, on a PCI Express hierarchy of devices on links or
//! over vfio-user, optionally behind a virtio-iommu or VT-d; `omega-vmm
//! --help` and `omega-remote --help` say how to use it.

mod api;
mod device_manager;
mod host;
mod hypervisor;
mod prometheus;
mod signals;
mod terminal;
mod vcpu_exits;

use anyhow::{Context, Result, ensure};
use device_manager::DeviceManager;
use hypervisor::{Arch, Hypervisor, Memory, Vm as _};
use log::{info, warn};
use machine::{
    Arch as _, Bus, Machine, Parts, SerialDevice, SerialInput, StopReason, Topology as _, acpi,
    numa,
};
use prometheus::Metrics;
use seccomp::Seccomp;
use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex, mpsc};
use terminal::Stdin;
use virtio_device::Console;
use vm_config::ConsoleOutput;

/// Where the guest's serial port and virtio console go.
#[derive(Debug)]
pub struct Consoles {
    pub serial: ConsoleOutput,
    pub console: ConsoleOutput,
}

/// What a reset of the guest does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnReset {
    /// Boots it again, from the kernel and initramfs as they then are.
    Reboot,
    /// Stops the VM.
    Exit,
}

/// Boots `config` and runs it until the guest or the user stops it; returns
/// the exit status for omega-vmm: 1 if the guest reset and `on_reset` is to
/// exit, else 0.
pub fn run(
    config: &vm_config::Vm,
    consoles: &Consoles,
    api_socket: Option<&Path>,
    on_reset: OnReset,
    seccomp: Seccomp,
) -> Result<u8> {
    ensure!(
        !(consoles.serial == ConsoleOutput::Tty && consoles.console == ConsoleOutput::Tty),
        "only one of the serial port and the console can be on the terminal"
    );
    host::validate(config, seccomp, host::HERE)?;
    let exit = mpsc::channel();
    signals::stop_vm(exit.0.clone())?;
    let topology = <Arch as machine::Arch>::Topology::new(config.cpus)?;
    let nodes = numa::nodes(config, topology, &Arch::ram(config.memory.0))?;
    let shared = config.shared_memory || config.pci.iter().any(vm_config::Device::maps_memory);
    let vm = Hypervisor::new(config.memory.0, shared, config.nested, topology)?;
    let Memory { ram, mmio64 } = vm.memory();
    let device_manager = DeviceManager::new(
        host::HERE,
        Arch::MAP,
        vm.msi_sender(),
        ram.clone(),
        vm.doorbells(),
        seccomp,
        topology.count(),
    );
    let _devices = Devices(Arc::clone(&device_manager));
    let mut input: Option<Box<dyn Write + Send>> = None;
    let mut uart = None;

    if let Some((out, tty)) = output(&consoles.serial)? {
        let serial = SerialDevice::new(vm.line(Arch::MAP.serial_irq)?, out)?;
        let serial = Arc::new(Mutex::new(serial));
        uart = Some(Arc::clone(&serial));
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
    device_manager.boot(config.pci.clone(), config.iommu)?;
    let metrics = api_socket.map(|_| Arc::<Metrics>::default());
    if let (Some(path), Some(metrics)) = (api_socket, &metrics) {
        let vmm = api::Vmm {
            device_manager: Arc::clone(&device_manager),
            vm: config.clone(),
            power_button: vm.line(Arch::MAP.power_button_irq)?,
            metrics: Arc::clone(metrics),
        };
        api::serve(path, vmm)?;
    }

    let parts = Parts {
        serial: uart.clone(),
        pci: Arc::clone(&device_manager),
        vtd: device_manager.remapping_unit(),
        exit: exit.0.clone(),
    };
    let mut machine = Machine::<Arch>::new(topology, nodes, mmio64.clone(), parts);
    machine.devices.extend(vm.devices());
    let bus = Arc::new(Bus::new(&machine.devices)?);
    let boot = || {
        let now = acpi::Boot {
            host_bridges: device_manager.host_bridges(),
            iommu: device_manager.iommu(),
            firmware: vm.firmware(),
        };
        let entry = machine.load(ram, config, now)?;
        vm.run(entry, &bus, &exit, seccomp, metrics.as_deref())
    };
    let stdin = input
        .map(|input| Stdin::start(input, exit.0.clone()))
        .transpose()?;
    let reboot = || {
        info!("the guest reset");
        if let Some(metrics) = &metrics {
            metrics.reboots.add(1);
        }
        device_manager.reset()?;
        if let Some(uart) = &uart {
            uart.lock().unwrap().reset();
        }
        vm.reset()?;
        boot()
    };
    seccomp.confine_process()?;
    let mut stopped = boot();
    while on_reset == OnReset::Reboot && matches!(stopped, Ok(StopReason::Reset)) {
        stopped = reboot();
    }
    drop(stdin);
    if let Some(path) = api_socket {
        drop(std::fs::remove_file(path));
    }
    Ok(exit_status(stopped?))
}

/// Removes every device when dropped, however the VM ends: the API may hold
/// the `DeviceManager` for longer.
struct Devices(Arc<DeviceManager>);

impl Drop for Devices {
    fn drop(&mut self) {
        self.0.remove_devices();
    }
}

fn exit_status(exit: StopReason) -> u8 {
    match exit {
        StopReason::Shutdown => {
            info!("the guest powered off");
            0
        }
        StopReason::Stopped => {
            info!("stopped");
            0
        }
        StopReason::Reset => {
            warn!("the guest reset");
            1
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
