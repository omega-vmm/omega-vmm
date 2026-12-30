use crate::device_factory::DeviceFactory;
use crate::fabric::Fabric;
use crate::prometheus::Metrics;
use crate::terminal::Stdin;
use crate::{api, host, signals};
use anyhow::{Context, Result, ensure};
use hypervisor::{Arch, Exits, Hotplug, Hypervisor, Memory, Vm as _};
use log::info;
use machine::{
    Arch as _, Bus, Linux, Machine, Parts, SerialDevice, SerialInput, Stop, StopReason,
    Topology as _, acpi, numa,
};
use pci::config_space::PortType;
use seccomp::Seccomp;
use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};
use virtio_device::{Console, HotplugMemory, Mem};
use vm_config::{ConsoleOutput, CpuList, Node};

/// How a VM is run, which is nothing to its guest.
#[derive(Clone, Debug, clap::Args)]
pub struct Options {
    /// The serial port, ttyS0: stdin and stdout, a file it writes to, or none.
    #[arg(long, value_name = "tty|file=PATH|off", default_value = "tty")]
    pub serial: ConsoleOutput,
    /// The virtio console, hvc0.
    #[arg(long, value_name = "tty|file=PATH|off", default_value = "off")]
    pub console: ConsoleOutput,
    /// Serve the REST API here, for omega-remote.
    #[arg(long, value_name = "PATH")]
    pub api_socket: Option<PathBuf>,
    /// Exit with status 1 when the guest resets, instead of booting it again
    /// with the devices it then has.
    #[arg(long)]
    pub no_reboot: bool,
    /// Hold each thread to the system calls it needs once the guest runs,
    /// or only log others to the kernel's log; on by default. macOS has only
    /// off.
    #[arg(
        long,
        value_enum,
        value_name = "on|log|off",
        default_value_t,
        hide_possible_values = true
    )]
    pub seccomp: Seccomp,
}

/// A VM with its devices, and its REST API if it has one, yet to boot.
///
/// Once it drops, however it ended, its devices are gone, and the API's
/// socket is. The fields drop in this order.
#[derive(Debug)]
pub struct Vm {
    config: vm_config::Vm,
    no_reboot: bool,
    seccomp: Seccomp,
    /// To be removed.
    _api_socket: Option<ApiSocket>,
    metrics: Option<Arc<Metrics>>,
    /// Where what is typed goes, if a console is on the terminal.
    input: Option<Input>,
    bus: Arc<Bus>,
    machine: Machine<Arch>,
    uart: Option<Arc<Mutex<SerialDevice>>>,
    devices: Devices,
    /// What may be plugged in, if any.
    hotplug_memory: Option<Arc<HotplugMemory>>,
    /// Last, for the devices use it.
    hypervisor: Hypervisor,
    exits: Exits,
}

impl Vm {
    /// Makes the VM that `config` describes, which it is refused for if this
    /// host cannot run it.
    pub fn new(config: vm_config::Vm, options: Options) -> Result<Self> {
        let Options {
            serial,
            console,
            api_socket,
            no_reboot,
            seccomp,
        } = options;
        ensure!(
            !(serial == ConsoleOutput::Tty && console == ConsoleOutput::Tty),
            "only one of the serial port and the console can be on the terminal"
        );
        host::validate(&config, seccomp, host::HERE)?;
        config.validate()?;
        let topology = <Arch as machine::Arch>::Topology::new(config.cpus)?;

        let exits = mpsc::channel();
        signals::stop_vm(exits.0.clone())?;
        let shared = config.shared_memory || config.pci.iter().any(vm_config::Device::maps_memory);
        let (memory, hotplug) = (config.memory.0, config.memory_hotplug.as_ref());
        let room = hotplug.map_or(0, |h| h.max.0 - memory);
        let hypervisor = Hypervisor::new(memory, room, shared, config.nested, topology)?;
        let numa = nodes(&config, topology, hypervisor.memory())?;
        let Memory { dma, mmio64, .. } = hypervisor.memory();
        let fabric = Fabric::new(Arch::MAP.ecam, mmio64.clone(), hypervisor.doorbells());
        let devices = Devices(Arc::clone(&fabric));
        let factory = DeviceFactory::new(
            &fabric,
            &Arch::MAP,
            hypervisor.msi_sender(),
            dma,
            seccomp,
            topology.count().min(host::HERE.disk_queues),
        );

        let mut input = None;
        let mut uart = None;
        if let Some((out, tty)) = output(&serial)? {
            let serial = SerialDevice::new(hypervisor.line(Arch::MAP.serial_irq)?, out)?;
            let serial = Arc::new(Mutex::new(serial));
            uart = Some(Arc::clone(&serial));
            if tty {
                input = Some(Input(Box::new(SerialInput(serial))));
            }
        }
        if let Some((out, tty)) = output(&console)? {
            let (console, pipe) = Console::new(out, tty)?;
            fabric.add(factory.virtio(Box::new(console), PortType::Integrated)?)?;
            if let Some(pipe) = pipe {
                input = Some(Input(Box::new(pipe)));
            }
        }
        let hotplug_memory = hotplug_memory(&config, &hypervisor);
        if let Some(memory) = &hotplug_memory {
            let device = Box::new(Mem::new(Arc::clone(memory)));
            fabric.add(factory.virtio(device, PortType::Integrated)?)?;
        }
        fabric.boot(&factory, config.pci.clone(), config.iommu)?;

        let parts = Parts {
            serial: uart.clone(),
            pci: Arc::clone(&fabric),
            vtd: fabric.remapping_unit(),
            stop: Stop::new({
                let exit = exits.0.clone();
                move |why| drop(exit.send(Ok(why)))
            }),
        };
        let mut machine = Machine::<Arch>::new(topology, numa, mmio64.clone(), parts);
        machine.devices.extend(hypervisor.devices());
        let bus = Arc::new(Bus::new(&machine.devices)?);

        let metrics = api_socket.as_ref().map(|_| Arc::<Metrics>::default());
        if let (Some(path), Some(metrics)) = (&api_socket, &metrics) {
            let vmm = api::Vmm {
                fabric,
                host: host::HERE,
                factory,
                vm: config.clone(),
                hotplug_memory: hotplug_memory.clone(),
                power_button: hypervisor.line(Arch::MAP.power_button_irq)?,
                metrics: Arc::clone(metrics),
            };
            api::serve(path, vmm)?;
        }
        Ok(Self {
            config,
            no_reboot,
            seccomp,
            _api_socket: api_socket.map(ApiSocket),
            metrics,
            input,
            bus,
            machine,
            uart,
            devices,
            hotplug_memory,
            hypervisor,
            exits,
        })
    }

    /// Boots the guest and runs it until it or the user stops it: a reset
    /// does only if it is not to boot again.
    pub fn run(mut self) -> Result<StopReason> {
        let input = self.input.take();
        let stdin = input
            .map(|Input(input)| Stdin::start(input, self.exits.0.clone()))
            .transpose()?;
        self.seccomp.confine_process()?;
        let mut stopped = self.boot();
        while !self.no_reboot && matches!(stopped, Ok(StopReason::Reset)) {
            stopped = self.reboot();
        }
        drop(stdin);
        stopped
    }

    fn boot(&self) -> Result<StopReason> {
        let Devices(fabric) = &self.devices;
        let boot = acpi::Boot {
            host_bridges: fabric.host_bridges(),
            iommu: fabric.iommu(),
            firmware: self.hypervisor.firmware(),
        };
        let linux = Linux {
            kernel: &self.config.kernel,
            initramfs: &self.config.initramfs,
            cmdline: &self.config.cmdline,
        };
        let ram = &self.hypervisor.memory().ram;
        let entry = self.machine.load(ram, linux, boot)?;
        let metrics = self.metrics.as_deref().map(|m| &m.hypervisor);
        (self.hypervisor).run(entry, &self.bus, &self.exits, self.seccomp, metrics)
    }

    fn reboot(&self) -> Result<StopReason> {
        info!("the guest reset");
        if let Some(metrics) = &self.metrics {
            metrics.reboots.add(1);
        }
        self.devices.0.reset()?;
        if let Some(uart) = &self.uart {
            uart.lock().unwrap().reset();
        }
        if let Some(memory) = &self.hotplug_memory {
            memory.unplug_all()?;
        }
        self.hypervisor.reset()?;
        self.boot()
    }
}

/// The NUMA nodes that `config` gives, with where memory may be plugged in;
/// for which to be in ACPI's tables, without any there is one of everything.
fn nodes(
    config: &vm_config::Vm,
    topology: <Arch as machine::Arch>::Topology,
    memory: &Memory,
) -> Result<Vec<numa::Node>> {
    let ram = Arch::ram(config.memory.0);
    let (Some(given), Some(place)) = (&config.memory_hotplug, &memory.hotplug) else {
        return numa::nodes(&config.numa, topology, &ram);
    };
    let one = [Node {
        cpus: CpuList((0..topology.count()).collect()),
        memory: config.memory,
        distances: Vec::new(),
    }];
    let all = if config.numa.is_empty() {
        &one[..]
    } else {
        &config.numa
    };
    let mut nodes = numa::nodes(all, topology, &ram)?;
    nodes[usize::from(given.numa)].hotplug = Some(place.region.clone());
    Ok(nodes)
}

/// The memory that may be plugged in, if any.
fn hotplug_memory(config: &vm_config::Vm, hypervisor: &Hypervisor) -> Option<Arc<HotplugMemory>> {
    let memory = hypervisor.memory();
    let Hotplug { region, block_size } = memory.hotplug.clone()?;
    let node = config.memory_hotplug.as_ref()?.numa.into();
    let (ram, blocks) = (memory.dma.clone(), hypervisor.hotplug_blocks());
    let memory = HotplugMemory::new(ram, region, block_size, blocks, node);
    Some(Arc::new(memory))
}

/// Removes every device when dropped, however the VM ends: the API may hold
/// the `Fabric` for longer.
#[derive(Debug)]
struct Devices(Arc<Fabric>);

impl Drop for Devices {
    fn drop(&mut self) {
        self.0.remove_devices();
    }
}

/// The API's socket, removed when dropped.
#[derive(Debug)]
struct ApiSocket(PathBuf);

impl Drop for ApiSocket {
    fn drop(&mut self) {
        drop(std::fs::remove_file(&self.0));
    }
}

struct Input(Box<dyn Write + Send>);

impl std::fmt::Debug for Input {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Input")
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
