//! A guest's accesses to a PCI Express hierarchy, as devices come and go.

#![no_main]

use arbitrary::Arbitrary;
use libfuzzer_sys::fuzz_target;
use pci::config_space::PortType;
use pci::{Access, MsiSender};
use pci_fabric::PciDevice;
use pci_fabric::port::Port;
use pci_fabric::root::RootComplex;
use pci_fabric::switch::Switch;
use pci_spec::aer::Error;
use seccomp::Seccomp;
use std::io;
use virtio_device::{Console, VirtioPci};
use vm_memory::GuestMemoryMmap;

const ECAM: u64 = 0xe000_0000;
const PORTS: [&str; 4] = ["rp0", "rp1", "sw0.0", "sw0.1"];

#[derive(Arbitrary, Debug)]
enum Op {
    Config {
        /// Most buses are empty.
        bus: u8,
        devfn: u8,
        register: u16,
        access: Bytes,
    },
    Memory {
        addr: u64,
        access: Bytes,
    },
    Io {
        port: u8,
        access: Bytes,
    },
    Plug {
        port: u8,
    },
    Unplug {
        port: u8,
    },
    Detect {
        port: u8,
    },
    Reset,
}

#[derive(Arbitrary, Debug)]
struct Bytes {
    write: bool,
    log2_len: u8,
    value: u64,
}

impl Bytes {
    fn access(&self, f: impl FnOnce(Access<'_>)) {
        let mut data = self.value.to_le_bytes();
        let data = &mut data[..1 << (self.log2_len % 4)];
        f(if self.write {
            Access::Write(data)
        } else {
            Access::Read(data)
        });
    }
}

fn console(ram: &GuestMemoryMmap, msi_sender: &MsiSender) -> Box<dyn PciDevice> {
    let console = Box::new(Console::new(Box::new(io::sink()), false).unwrap().0);
    let kind = PortType::Endpoint;
    Box::new(VirtioPci::new(console, kind, &ram.into(), msi_sender.clone(), Seccomp::Off).unwrap())
}

fuzz_target!(|ops: Vec<Op>| {
    let ram = guest_ram::shared(std::slice::from_ref(&(0..0x1_0000))).unwrap();
    let msi_sender = MsiSender::new(|_, _| {});
    let root = RootComplex::new(ECAM..ECAM + 0x1000_0000);
    let mut switch = Switch::new("sw0", 2, 2, &msi_sender);
    switch
        .port_mut("sw0.0")
        .unwrap()
        .insert(console(&ram, &msi_sender), ());
    let mut rp0 = Port::root("rp0", 1, msi_sender.clone(), true);
    rp0.insert(switch, ());
    root.change().add(0, rp0).unwrap();
    root.change()
        .add(1, Port::root("rp1", 4, msi_sender.clone(), false))
        .unwrap();
    root.change().number_buses().unwrap();
    for op in ops {
        let id = |n: u8| PORTS[usize::from(n) % PORTS.len()];
        match op {
            Op::Config {
                bus,
                devfn,
                register,
                access,
            } => {
                let at = u64::from(bus % 40) << 20 | u64::from(devfn) << 12;
                access.access(|a| root.mmio(ECAM + at + u64::from(register % 0x1000), a));
            }
            Op::Memory { addr, access } => access.access(|a| root.mmio(addr, a)),
            Op::Io { port, access } => access.access(|a| root.pio(0xcf8 + u16::from(port % 8), a)),
            Op::Plug { port } => {
                if let Some(port) = root.change().port_mut(id(port)) {
                    drop(port.plug(console(&ram, &msi_sender), ()));
                }
            }
            Op::Unplug { port } => {
                root.change().port_mut(id(port)).map(Port::unplug);
            }
            Op::Detect { port } => {
                if let Some(port) = root.change().port_mut(id(port)) {
                    port.detect(Error::BadTlp);
                }
            }
            Op::Reset => {
                root.reset();
                root.change().number_buses().unwrap();
            }
        }
        root.route_errors();
        let routing = root.routing().get();
        drop((
            routing.doorbells(),
            routing.translated(),
            routing.counts(),
            root.hierarchy().ports(),
        ));
    }
});
