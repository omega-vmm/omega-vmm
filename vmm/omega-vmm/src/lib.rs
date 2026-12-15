//! A KVM VMM that boots Linux on a PCI Express hierarchy of devices on
//! TLP links or vfio-user, optionally behind a virtio-iommu; `omega-vmm --help` and
//! `omega-remote --help` say how to use it.

mod acpi;
mod api;
mod boot;
mod fabric;
mod layout;
mod numa;
mod topology;
mod vm;

use anyhow::{Context, Result};
use fabric::Fabric;
use log::{info, warn};
use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use topology::Topology;
use vmm_api::config::{ConsoleTo, Vm};
use vmm_virtio::{Console, Stdin};

/// Boots `config` and runs it until the guest stops it; returns the exit
/// status for vmm.
pub fn run(config: &Vm, console: &ConsoleTo, api_socket: Option<&Path>) -> Result<u8> {
    let topology = Topology::new(config.cpus)?;
    let nodes = numa::nodes(config, &topology, &layout::ram(config.memory.0))?;
    let vm = vm::Vm::new(config.memory.0)?;
    let fabric = Arc::new(Fabric::new(vm.irq(), vm.mem.clone(), vm.io_events()));
    let add_console = |out: Box<dyn Write + Send>, input: bool| {
        let (console, input) = Console::new(out, input)?;
        fabric.add(Box::new(console)).map(|_| input)
    };
    let input = match console {
        ConsoleTo::Tty => add_console(Box::new(std::io::stdout()), true)?,
        ConsoleTo::File(path) => {
            let file = File::create(path).with_context(|| path.display().to_string())?;
            add_console(Box::new(file), false)?
        }
        ConsoleTo::Off => None,
    };
    fabric.boot(&config.pci)?;
    if let Some(path) = api_socket {
        api::serve(path, Arc::clone(&fabric), config.clone())?;
    }

    let platform = acpi::Platform {
        topology,
        numa: &nodes,
        host_bridges: fabric.host_bridges(),
        viot: fabric.viot(),
    };
    let rsdp = acpi::write(&vm.mem, platform)?;
    let entry = boot::load(&vm.mem, config, rsdp)?;
    let stdin = input.map(Stdin::start).transpose()?;
    let exit = vm.run(&topology, entry, &fabric);
    drop(stdin);
    if let Some(path) = api_socket {
        drop(std::fs::remove_file(path));
    }
    let exit = exit?;
    match exit {
        vm::Exit::Reset => warn!("the guest reset; omega-vmm does not reboot"),
        vm::Exit::PowerOff | vm::Exit::Status(_) => info!("guest stopped: {exit:?}"),
    }
    Ok(exit.status())
}
