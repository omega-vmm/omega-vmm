//! Hardware-reduced ACPI.
//!
//! It has the PCI Express host bridges and their ECAM, the serial port and
//! power button, the NUMA nodes of CPUs, memory and host bridges, and the
//! IOMMU's place in the hierarchy; from the architecture, the CPUs, their
//! interrupt controller and how the guest powers off.

use crate::numa::Node;
use crate::{Arch, Machine, PlatformDevice, Region};
use acpi_tables::aml::{self, AddressSpace, AddressSpaceCacheable};
use acpi_tables::fadt::{FADTBuilder, Flags};
use acpi_tables::mcfg::MCFG;
use acpi_tables::rsdp::Rsdp;
use acpi_tables::sdt::Sdt;
use acpi_tables::srat::MemoryAffinity;
use acpi_tables::viot::{PciDevice, PciRange, VIOT, VirtIoPciIommu};
use acpi_tables::xsdt::XSDT;
use acpi_tables::{Aml, AmlSink};
use anyhow::{Result, ensure};
use pci::Bdf;
use std::ops::{Range, RangeInclusive};
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

pub(crate) const OEM: [u8; 6] = *b"OMEGA ";
pub(crate) const TABLE: [u8; 8] = *b"OMEGAVMM";
/// What a power button is notified of when pressed.
const BUTTON_PRESSED: u8 = 0x80;
/// The `_OSC` UUID of a PCI host bridge (PCI Firmware 3.3, 4.5.1).
const HOST_BRIDGE_UUID: &str = "33DB4D5B-1FF7-401C-9657-7441C03DD766";
/// The `_DSM` UUID of PCI (PCI Firmware 3.3, 4.6), and its function that
/// says whether the OS may ignore the boot configuration (4.6.5).
const PCI_DSM_UUID: &str = "E5C937D0-3553-4D7A-9117-EA4D19C3434D";
const DSM_KEEP_BOOT_CONFIG: u8 = 5;
/// The controls in `_OSC`'s third DW that the OS may have: native hot-plug,
/// power management events, Advanced Error Reporting and the PCI Express
/// Capability. Not SHPC hot-plug, LTR or DPC, which nothing here has.
const OSC_CONTROLS: u32 = 1 << 0 | 1 << 2 | 1 << 3 | 1 << 4;
/// `_OSC`'s first DW, as it returns: what was wrong with the request.
const OSC_UNRECOGNIZED_UUID: u32 = 1 << 2;
const OSC_UNRECOGNIZED_REVISION: u32 = 1 << 3;
const OSC_CAPABILITIES_MASKED: u32 = 1 << 4;

/// What the tables say of a machine that may change from one start to the
/// next.
#[derive(Debug)]
pub struct Boot<A: Arch> {
    /// Each host bridge's NUMA node and buses, host bridge 0's first.
    pub host_bridges: Vec<(u8, RangeInclusive<u8>)>,
    pub iommu: Option<Iommu>,
    pub firmware: A::Firmware,
}

/// An IOMMU, and what it translates.
#[derive(Debug)]
pub enum Iommu {
    /// A virtio-iommu's address, and the buses whose requests it
    /// translates.
    Virtio(Bdf, Vec<RangeInclusive<u8>>),
    /// VT-d's remapping unit by its registers' address, and the root ports
    /// whose devices it is for.
    Intel(u64, Vec<Bdf>),
}

/// Writes the tables of `m`; returns the RSDP's address.
pub fn write<A: Arch>(mem: &GuestMemoryMmap, m: &Machine<A>, boot: Boot<A>) -> Result<u64> {
    let mut tables = Tables {
        mem,
        map: &A::MAP.acpi,
        next: A::MAP.acpi.start,
    };
    let rsdp_at = tables.reserve(Rsdp::len());
    let numa = !m.numa.is_empty();
    let dsdt = tables.put(dsdt(m, &boot.host_bridges).as_slice())?;

    let mut fadt = FADTBuilder::new(OEM, TABLE, 1)
        .flag(Flags::HwReducedAcpi)
        .dsdt_64(dsdt);
    A::fadt(&mut fadt, boot.firmware);
    let fadt = tables.put(&bytes(&fadt.finalize()))?;

    // As far as the host bridges' _CRS: Linux takes no ECAM that covers less.
    let last_bus = boot.host_bridges.last().map_or(0, |(_, b)| *b.end());
    let mut mcfg = MCFG::new(OEM, TABLE, 1);
    mcfg.add_ecam(A::MAP.ecam.start, 0, 0, last_bus);
    let mcfg = tables.put(&bytes(&mcfg))?;

    let mut xsdt = XSDT::new(OEM, TABLE, 1);
    xsdt.add_entry(fadt);
    for t in A::tables(m.topology, boot.firmware) {
        xsdt.add_entry(tables.put(&t)?);
    }
    xsdt.add_entry(mcfg);
    if numa {
        xsdt.add_entry(tables.put(srat::<A>(m.topology, &m.numa).as_slice())?);
        xsdt.add_entry(tables.put(slit(&m.numa).as_slice())?);
    }
    match boot.iommu {
        Some(Iommu::Virtio(at, buses)) => {
            xsdt.add_entry(tables.put(&bytes(&viot_table(at, buses)))?);
        }
        Some(Iommu::Intel(registers, ports)) => {
            xsdt.add_entry(tables.put(dmar(registers, &ports).as_slice())?);
        }
        None => {}
    }
    let xsdt = tables.put(&bytes(&xsdt))?;
    mem.write_slice(&bytes(&Rsdp::new(OEM, xsdt)), GuestAddress(rsdp_at))?;
    Ok(rsdp_at)
}

struct Tables<'a> {
    mem: &'a GuestMemoryMmap,
    map: &'a Range<u64>,
    next: u64,
}

impl Tables<'_> {
    const fn reserve(&mut self, len: usize) -> u64 {
        let at = self.next;
        self.next = (at + len as u64).next_multiple_of(16);
        at
    }

    fn put(&mut self, data: &[u8]) -> Result<u64> {
        let at = self.reserve(data.len());
        ensure!(self.next <= self.map.end, "ACPI tables overflow");
        self.mem.write_slice(data, GuestAddress(at))?;
        Ok(at)
    }
}

pub(crate) fn bytes(t: &dyn Aml) -> Vec<u8> {
    let mut v = Vec::new();
    t.to_aml_bytes(&mut v);
    v
}

/// Endpoint IDs are Requester IDs.
fn viot_table(iommu: Bdf, buses: Vec<RangeInclusive<u8>>) -> VIOT {
    let mut viot = VIOT::new(OEM, TABLE, 1);
    let pci = |b: Bdf| PciDevice::new(0, b.bus, b.dev(), b.func());
    let handle = viot.add_virtio_pci_iommu(VirtIoPciIommu::new(pci(iommu)));
    for b in buses {
        let (first, last) = (Bdf::new(*b.start(), 0, 0), Bdf::new(*b.end(), 31, 7));
        viot.add_pci_range(PciRange::new(pci(first), pci(last), &handle));
    }
    viot
}

/// The remapping unit for the devices below `ports`, which may use Address
/// Translation Services.
fn dmar(registers: u64, ports: &[Bdf]) -> Sdt {
    const HOST_ADDRESS_WIDTH: u8 = 48;
    const DRHD: u16 = 0;
    const ATSR: u16 = 2;
    const PCI_SUB_HIERARCHY: u8 = 2;
    let mut dmar = Sdt::new(*b"DMAR", 48, 1, OEM, TABLE, 1);
    dmar.write_u8(36, HOST_ADDRESS_WIDTH - 1);
    let scopes: Vec<u8> = (ports.iter())
        .flat_map(|p| [PCI_SUB_HIERARCHY, 8, 0, 0, 0, p.bus, p.dev(), p.func()])
        .collect();
    let mut drhd = Vec::new();
    drhd.extend(DRHD.to_le_bytes());
    drhd.extend((16 + scopes.len() as u16).to_le_bytes());
    drhd.extend([0, 0]);
    drhd.extend(0_u16.to_le_bytes());
    drhd.extend(registers.to_le_bytes());
    drhd.extend(&scopes);
    dmar.append_slice(&drhd);
    let mut atsr = Vec::new();
    atsr.extend(ATSR.to_le_bytes());
    atsr.extend((8 + scopes.len() as u16).to_le_bytes());
    atsr.extend([0, 0]);
    atsr.extend(0_u16.to_le_bytes());
    atsr.extend(&scopes);
    dmar.append_slice(&atsr);
    dmar
}

/// Each vCPU's and each piece of RAM's node. Where memory may be plugged in,
/// there is none yet, but Linux on x86-64 is to know as it boots how high it
/// may go: so far its direct map reaches, and only if some is past what
/// 32-bit devices address does it set memory aside to copy theirs through.
fn srat<A: Arch>(topology: A::Topology, nodes: &[Node]) -> Sdt {
    let mut srat = Sdt::new(*b"SRAT", 48, 3, OEM, TABLE, 1);
    srat.write_u32(36, 1);
    for (domain, node) in (0_u32..).zip(nodes) {
        for &cpu in &node.cpus {
            srat.append_slice(&A::cpu_affinity(topology, cpu, domain));
        }
        for r in &node.memory {
            let memory = MemoryAffinity::new(domain, r.start, r.end - r.start).enabled();
            srat.append_slice(&bytes(&memory));
        }
        if let Some(r) = &node.hotplug {
            let memory = MemoryAffinity::new(domain, r.start, r.end - r.start);
            srat.append_slice(&bytes(&memory.enabled().hotpluggable()));
        }
    }
    srat
}

/// The distance from each node to each, row by row. `acpi_tables`'s SLIT
/// sets both directions at once, and a node's distances need not match.
fn slit(nodes: &[Node]) -> Sdt {
    let mut slit = Sdt::new(*b"SLIT", 44, 1, OEM, TABLE, 1);
    slit.write_u64(36, nodes.len() as u64);
    for n in nodes {
        slit.append_slice(&n.distances);
    }
    slit
}

/// Host bridge `i` of `n`'s share of `window`.
pub const fn share(window: &Range<u64>, i: usize, n: usize) -> Range<u64> {
    let len = ((window.end - window.start) / n as u64) & !0xf_ffff;
    let start = window.start + len * i as u64;
    start..start + len
}

/// A host bridge's `_DSM` method, which says that the OS is to keep what
/// memory the bridges below have: Linux on Arm else assigns it all again.
/// `Arg0` is the UUID and `Arg2` the function.
struct Dsm;

impl Aml for Dsm {
    fn to_aml_bytes(&self, sink: &mut dyn AmlSink) {
        let (uuid, function) = (aml::Arg(0), aml::Arg(2));
        let functions = aml::BufferData::new(vec![1 | 1 << DSM_KEEP_BOOT_CONFIG]);
        let none = aml::BufferData::new(vec![0]);
        aml::Method::new(
            "_DSM".into(),
            4,
            false,
            vec![
                &aml::If::new(
                    &aml::Equal::new(&uuid, &aml::Uuid::new(PCI_DSM_UUID)),
                    vec![
                        &aml::If::new(
                            &aml::Equal::new(&function, &aml::ZERO),
                            vec![&aml::Return::new(&functions)],
                        ),
                        &aml::If::new(
                            &aml::Equal::new(&function, &DSM_KEEP_BOOT_CONFIG),
                            vec![&aml::Return::new(&aml::ZERO)],
                        ),
                    ],
                ),
                &aml::Return::new(&none),
            ],
        )
        .to_aml_bytes(sink);
    }
}

/// A host bridge's `_OSC` method: `Arg0` is the UUID, `Arg1` the revision
/// and `Arg3` the capabilities, which it returns.
struct Osc;

impl Aml for Osc {
    fn to_aml_bytes(&self, sink: &mut dyn AmlSink) {
        let (status, control) = (aml::Path::new("CDW1"), aml::Path::new("CDW3"));
        let (uuid, revision, capabilities) = (aml::Arg(0), aml::Arg(1), aml::Arg(3));
        let granted = aml::Local(0);

        let set = |bit: &'static u32| aml::Or::new(&status, &status, bit);
        let [unknown_uuid, unknown_revision, masked] = [
            set(&OSC_UNRECOGNIZED_UUID),
            set(&OSC_UNRECOGNIZED_REVISION),
            set(&OSC_CAPABILITIES_MASKED),
        ];
        let host_bridge = aml::Uuid::new(HOST_BRIDGE_UUID);
        aml::Method::new(
            "_OSC".into(),
            4,
            true,
            vec![
                &aml::CreateDWordField::new(&status, &capabilities, &aml::ZERO),
                &aml::If::new(
                    &aml::Equal::new(&uuid, &host_bridge),
                    vec![
                        &aml::CreateDWordField::new(&control, &capabilities, &8_u8),
                        &aml::If::new(
                            &aml::NotEqual::new(&revision, &aml::ONE),
                            vec![&unknown_revision],
                        ),
                        &aml::And::new(&granted, &control, &OSC_CONTROLS),
                        &aml::If::new(&aml::NotEqual::new(&granted, &control), vec![&masked]),
                        &aml::Store::new(&control, &granted),
                    ],
                ),
                &aml::Else::new(vec![&unknown_uuid]),
                &aml::Return::new(&capabilities),
            ],
        )
        .to_aml_bytes(sink);
    }
}

fn dsdt<A: Arch>(m: &Machine<A>, host_bridges: &[(u8, RangeInclusive<u8>)]) -> Sdt {
    let numa = !m.numa.is_empty();
    let ports = A::MAP.pci_config_io.as_ref().map(io_ports);
    let mut dsdt = Sdt::new(*b"DSDT", 36, 6, OEM, TABLE, 1);
    for (i, (node, buses)) in host_bridges.iter().enumerate() {
        let n = host_bridges.len();
        let (mmio32, mmio64) = (share(&A::MAP.mmio32, i, n), share(&m.mmio64, i, n));
        let mmio32 = AddressSpace::new_memory(
            AddressSpaceCacheable::NotCacheable,
            true,
            mmio32.start as u32,
            (mmio32.end - 1) as u32,
            None,
        );
        let mmio64 = AddressSpace::new_memory(
            AddressSpaceCacheable::NotCacheable,
            true,
            mmio64.start,
            mmio64.end - 1,
            None,
        );
        let bus_numbers =
            AddressSpace::new_bus_number(u16::from(*buses.start()), u16::from(*buses.end()));
        let mut crs: Vec<&dyn Aml> = vec![&bus_numbers, &mmio32, &mmio64];
        if let Some(ports) = ports.as_ref().filter(|_| i == 0) {
            crs.insert(1, ports);
        }
        let crs = aml::ResourceTemplate::new(crs);
        let (uid, bbn, pxm) = (i, *buses.start(), u32::from(*node));
        let osc = Osc;
        let hid = aml::Name::new("_HID".into(), &aml::EISAName::new("PNP0A08"));
        let cid = aml::Name::new("_CID".into(), &aml::EISAName::new("PNP0A03"));
        let uid = aml::Name::new("_UID".into(), &uid);
        let seg = aml::Name::new("_SEG".into(), &aml::ZERO);
        let bbn = aml::Name::new("_BBN".into(), &bbn);
        let crs = aml::Name::new("_CRS".into(), &crs);
        let pxm = aml::Name::new("_PXM".into(), &pxm);
        let coherent = aml::Name::new("_CCA".into(), &aml::ONE);
        let mut body: Vec<&dyn Aml> = vec![&hid, &cid, &uid, &seg, &bbn, &crs, &osc, &Dsm];
        if A::SAY_COHERENT {
            body.push(&coherent);
        }
        if numa {
            body.push(&pxm);
        }
        let path = format!("_SB_.PC{i:02X}");
        dsdt.append_slice(&bytes(&aml::Device::new(path.as_str().into(), body)));
    }
    for device in &m.devices {
        if let Some(aml) = device.aml {
            dsdt.append_slice(&aml(device));
        }
    }
    dsdt.append_slice(&A::cpus(m.topology));
    dsdt
}

/// The device `path`, whose names are `body`.
fn device(path: &str, body: Vec<&dyn Aml>) -> Vec<u8> {
    bytes(&aml::Device::new(path.into(), body))
}

/// Has the guest's OS leave the ECAM alone.
pub(crate) fn ecam(d: &PlatformDevice) -> Vec<u8> {
    device(
        "_SB_.MRES",
        vec![
            &aml::Name::new("_HID".into(), &aml::EISAName::new("PNP0C02")),
            &aml::Name::new("_UID".into(), &aml::ONE),
            &resources(d, false),
        ],
    )
}

pub(crate) fn serial(d: &PlatformDevice) -> Vec<u8> {
    device(
        "_SB_.COM1",
        vec![
            &aml::Name::new("_HID".into(), &aml::EISAName::new("PNP0501")),
            &aml::Name::new("_UID".into(), &aml::ZERO),
            &resources(d, true),
        ],
    )
}

/// Hardware-reduced ACPI has no fixed power button: a Generic Event Device
/// notifies one that is a device.
pub(crate) fn power_button(d: &PlatformDevice) -> Vec<u8> {
    let button = device(
        "_SB_.PWRB",
        vec![
            &aml::Name::new("_HID".into(), &aml::EISAName::new("PNP0C0C")),
            &aml::Name::new("_UID".into(), &aml::ZERO),
        ],
    );
    let events = device(
        "_SB_.GED_",
        vec![
            &aml::Name::new("_HID".into(), &"ACPI0013"),
            &aml::Name::new("_UID".into(), &aml::ZERO),
            &resources(d, true),
            &aml::Method::new(
                "_EVT".into(),
                1,
                true,
                vec![&aml::Notify::new(&aml::Path::new("PWRB"), &BUTTON_PRESSED)],
            ),
        ],
    );
    [button, events].concat()
}

/// The `_CRS` of `d`: its registers, which the guest may write if `writable`,
/// and its interrupt.
fn resources(d: &PlatformDevice, writable: bool) -> Raw {
    let registers = d.at.as_ref().map(|at| match at {
        Region::Mmio(r, _) => {
            let (start, len) = (r.start as u32, (r.end - r.start) as u32);
            Raw(bytes(&aml::Memory32Fixed::new(writable, start, len)))
        }
        Region::Ports(r, _) => Raw(bytes(&io_ports(r))),
    });
    let irq = (d.irq).map(|n| Raw(bytes(&aml::Interrupt::new(true, true, false, false, n))));
    let mut all: Vec<&dyn Aml> = Vec::new();
    for part in [&registers, &irq].into_iter().flatten() {
        all.push(part);
    }
    let all = aml::ResourceTemplate::new(all);
    Raw(bytes(&aml::Name::new("_CRS".into(), &all)))
}

fn io_ports(r: &Range<u16>) -> aml::IO {
    aml::IO::new(r.start, r.start, 1, (r.end - r.start) as u8)
}

/// AML as it is.
pub(crate) struct Raw(pub Vec<u8>);

impl Aml for Raw {
    fn to_aml_bytes(&self, sink: &mut dyn AmlSink) {
        sink.vec(&self.0);
    }
}

#[cfg(test)]
mod tests;
