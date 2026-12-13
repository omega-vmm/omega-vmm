//! A KVM VMM that boots Linux on a PCI Express hierarchy of vfio-user
//! devices; `vmm --help` and `vmm-remote --help` say how to use it.

mod acpi;
pub mod api;
mod boot;
pub mod config;
mod console;
mod fabric;
mod layout;
mod pci;
mod vfio;
mod vm;

use anyhow::{Context, Result};
use config::{ConsoleTo, Vm};
use console::{Console, Stdin};
use fabric::Fabric;
use log::{info, warn};
use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;

/// Boots `config` and runs it until the guest stops it; returns the exit
/// status for vmm.
pub fn run(config: &Vm, console: &ConsoleTo, api_socket: Option<&Path>) -> Result<u8> {
    let vm = vm::Vm::new(config.memory.0)?;
    let fabric = Arc::new(Fabric::new(vm.irq(), vm.mem.clone()));
    let add_console = |out: Box<dyn Write + Send>| {
        let console = Console::new(vm.mem.clone(), out, vm.irq());
        let input = console.input();
        fabric.add(Box::new(console)).map(|()| input)
    };
    let input = match console {
        ConsoleTo::Tty => Some(add_console(Box::new(std::io::stdout()))?),
        ConsoleTo::File(path) => {
            let file = File::create(path).with_context(|| path.display().to_string())?;
            add_console(Box::new(file))?;
            None
        }
        ConsoleTo::Off => None,
    };
    fabric.boot(&config.pci)?;
    if let Some(path) = api_socket {
        api::serve(path, Arc::clone(&fabric), config.clone())?;
    }

    let cpus = config.cpus.get();
    let rsdp = acpi::write(&vm.mem, cpus)?;
    let entry = boot::load(&vm.mem, config, rsdp)?;
    let stdin = input.map(Stdin::start).transpose()?;
    let exit = vm.run(cpus, entry, &fabric);
    drop(stdin);
    if let Some(path) = api_socket {
        drop(std::fs::remove_file(path));
    }
    let exit = exit?;
    match exit {
        vm::Exit::Reset => warn!("the guest reset; vmm does not reboot"),
        vm::Exit::PowerOff | vm::Exit::Status(_) => info!("guest stopped: {exit:?}"),
    }
    Ok(exit.status())
}
