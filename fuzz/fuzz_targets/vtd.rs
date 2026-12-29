//! The VT-d remapping unit's registers, and the tables and invalidation
//! queue in the RAM they point to.

#![no_main]

use arbitrary::Arbitrary;
use libfuzzer_sys::fuzz_target;
use pci_fabric::dma;
use pci_fabric::{Bdf, Irq};
use std::sync::Arc;
use vm_memory::{Bytes, GuestAddress};
use vtd::RemappingUnit;

const PAGES: u64 = 16;

#[derive(Arbitrary, Debug)]
enum Op {
    /// An entry that points to a page of RAM.
    Entry {
        page: u8,
        index: u16,
        to: u8,
        bits: u16,
    },
    /// All of a page's entries.
    Fill {
        page: u8,
        to: u8,
        bits: u16,
    },
    Ram {
        at: u16,
        value: u64,
    },
    /// A register that points to a page of RAM.
    Point {
        register: Register,
        page: u8,
        bits: u16,
    },
    Write {
        register: u16,
        value: u64,
    },
    Write32 {
        register: u16,
        value: u32,
    },
    Read {
        register: u16,
    },
    Dma {
        addr: u64,
    },
    Reset,
}

#[derive(Arbitrary, Debug)]
enum Register {
    RootTable = 0x20,
    QueueTail = 0x88,
    QueueAddress = 0x90,
}

fuzz_target!(|input: (bool, Vec<Op>)| {
    let (caching, ops) = input;
    let ram = guest_ram::shared(std::slice::from_ref(&(0..PAGES << 12))).unwrap();
    let unit = RemappingUnit::new(ram.clone(), Irq::new(|_, _| {}), caching);
    let functions = [dma::memory(&ram), dma::memory(&ram)];
    let at = |n: u16| Bdf::from_id(n);
    unit.sync(vec![
        (at(0), Arc::clone(functions[0].iommu())),
        (at(0x100), Arc::clone(functions[1].iommu())),
    ]);
    let entry = |to: u8, bits: u16| (u64::from(to) % PAGES) << 12 | u64::from(bits & 0xfff);
    for op in ops {
        match op {
            Op::Entry {
                page,
                index,
                to,
                bits,
            } => {
                let at = (u64::from(page) % PAGES) << 12 | u64::from(index % 512) * 8;
                ram.write_obj(entry(to, bits), GuestAddress(at)).unwrap();
            }
            Op::Fill { page, to, bits } => {
                let at = (u64::from(page) % PAGES) << 12;
                ram.write_obj([entry(to, bits); 32], GuestAddress(at))
                    .unwrap();
                for n in 1..16 {
                    ram.write_obj([entry(to, bits); 32], GuestAddress(at + n * 256))
                        .unwrap();
                }
            }
            Op::Ram { at, value } => drop(ram.write_obj(value, GuestAddress(at.into()))),
            Op::Point {
                register,
                page,
                bits,
            } => {
                unit.write(register as u64, &entry(page, bits).to_le_bytes());
            }
            Op::Write { register, value } => {
                unit.write(u64::from(register & 0xff8), &value.to_le_bytes());
            }
            Op::Write32 { register, value } => {
                unit.write(u64::from(register & 0xffc), &value.to_le_bytes());
            }
            Op::Read { register } => unit.read(u64::from(register & 0xffc), &mut [0; 4]),
            Op::Dma { addr } => {
                for memory in &functions {
                    drop(memory.read_obj::<u64>(GuestAddress(addr)));
                    memory.iommu().translation(addr);
                }
            }
            Op::Reset => unit.reset(),
        }
    }
});
