//! Hardware-reduced ACPI.
//!
//! It has the PCI Express host bridges and their ECAM, the serial port and
//! power button, the NUMA nodes of CPUs, memory and host bridges, and the
//! IOMMU's place in the hierarchy; from the architecture, the CPUs, their
//! interrupt controller and how the guest powers off.

use crate::Arch;
use crate::numa::Node;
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
use std::ops::{Range, RangeInclusive};
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};
use vmm_pci::Bdf;

pub(crate) const OEM: [u8; 6] = *b"OMEGA ";
pub(crate) const TABLE: [u8; 8] = *b"OMEGAVMM";
/// What a power button is notified of when pressed.
const BUTTON_PRESSED: u8 = 0x80;
/// The `_OSC` UUID of a PCI host bridge (PCI Firmware 3.3, 4.5.1).
const HOST_BRIDGE_UUID: &str = "33DB4D5B-1FF7-401C-9657-7441C03DD766";
/// The controls in `_OSC`'s third DW that the OS may have: native hot-plug,
/// power management events, Advanced Error Reporting and the PCI Express
/// Capability. Not SHPC hot-plug, LTR or DPC, which nothing here has.
const OSC_CONTROLS: u32 = 1 << 0 | 1 << 2 | 1 << 3 | 1 << 4;
/// `_OSC`'s first DW, as it returns: what was wrong with the request.
const OSC_UNRECOGNIZED_UUID: u32 = 1 << 2;
const OSC_UNRECOGNIZED_REVISION: u32 = 1 << 3;
const OSC_CAPABILITIES_MASKED: u32 = 1 << 4;

/// What the tables describe.
#[derive(Debug)]
pub struct Platform<'a, A: Arch> {
    pub topology: A::Topology,
    /// Empty for a VM without NUMA nodes, which has no SRAT or SLIT.
    pub numa: &'a [Node],
    /// Each host bridge's NUMA node and buses, host bridge 0's first.
    pub host_bridges: Vec<(u8, RangeInclusive<u8>)>,
    pub mmio64: Range<u64>,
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

/// Writes the tables; returns the RSDP's address.
pub fn write<A: Arch>(mem: &GuestMemoryMmap, p: Platform<'_, A>) -> Result<u64> {
    let mut tables = Tables {
        mem,
        map: &A::MAP.acpi,
        next: A::MAP.acpi.start,
    };
    let rsdp_at = tables.reserve(Rsdp::len());
    let numa = !p.numa.is_empty();
    let dsdt = tables.put(dsdt(&p).as_slice())?;

    let mut fadt = FADTBuilder::new(OEM, TABLE, 1)
        .flag(Flags::HwReducedAcpi)
        .dsdt_64(dsdt);
    A::fadt(&mut fadt, &p);
    let fadt = tables.put(&bytes(&fadt.finalize()))?;

    let mut mcfg = MCFG::new(OEM, TABLE, 1);
    mcfg.add_ecam(A::MAP.ecam.start, 0, 0, 255);
    let mcfg = tables.put(&bytes(&mcfg))?;

    let mut xsdt = XSDT::new(OEM, TABLE, 1);
    xsdt.add_entry(fadt);
    for t in A::tables(&p) {
        xsdt.add_entry(tables.put(&t)?);
    }
    xsdt.add_entry(mcfg);
    if numa {
        xsdt.add_entry(tables.put(srat::<A>(p.topology, p.numa).as_slice())?);
        xsdt.add_entry(tables.put(slit(p.numa).as_slice())?);
    }
    match p.iommu {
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

/// Each vCPU's and each piece of RAM's node.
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
const fn share(window: &Range<u64>, i: usize, n: usize) -> Range<u64> {
    let len = ((window.end - window.start) / n as u64) & !0xf_ffff;
    let start = window.start + len * i as u64;
    start..start + len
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

fn dsdt<A: Arch>(p: &Platform<'_, A>) -> Sdt {
    let (host_bridges, mmio64, topology) = (&p.host_bridges, &p.mmio64, p.topology);
    let numa = !p.numa.is_empty();
    let mut dsdt = Sdt::new(*b"DSDT", 36, 6, OEM, TABLE, 1);
    for (i, (node, buses)) in host_bridges.iter().enumerate() {
        let n = host_bridges.len();
        let (mmio32, mmio64) = (share(&A::MAP.mmio32, i, n), share(mmio64, i, n));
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
        let ports = A::host_bridge_ports();
        let mut crs: Vec<&dyn Aml> = vec![&bus_numbers, &mmio32, &mmio64];
        if let Some(ports) = ports.as_ref().filter(|_| i == 0) {
            crs.insert(1, &**ports);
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
        let mut body: Vec<&dyn Aml> = vec![&hid, &cid, &uid, &seg, &bbn, &crs, &osc];
        if A::SAY_COHERENT {
            body.push(&coherent);
        }
        if numa {
            body.push(&pxm);
        }
        let path = format!("_SB_.PC{i:02X}");
        dsdt.append_slice(&bytes(&aml::Device::new(path.as_str().into(), body)));
    }
    let ecam = &A::MAP.ecam;
    let ecam = aml::Memory32Fixed::new(false, ecam.start as u32, (ecam.end - ecam.start) as u32);
    dsdt.append_slice(&bytes(&aml::Device::new(
        "_SB_.MRES".into(),
        vec![
            &aml::Name::new("_HID".into(), &aml::EISAName::new("PNP0C02")),
            &aml::Name::new("_UID".into(), &aml::ONE),
            &aml::Name::new("_CRS".into(), &aml::ResourceTemplate::new(vec![&ecam])),
        ],
    )));
    let com1 = A::serial_registers();
    let com1_irq = aml::Interrupt::new(true, true, false, false, A::MAP.com1_irq);
    dsdt.append_slice(&bytes(&aml::Device::new(
        "_SB_.COM1".into(),
        vec![
            &aml::Name::new("_HID".into(), &aml::EISAName::new("PNP0501")),
            &aml::Name::new("_UID".into(), &aml::ZERO),
            &aml::Name::new(
                "_CRS".into(),
                &aml::ResourceTemplate::new(vec![&*com1, &com1_irq]),
            ),
        ],
    )));
    // Hardware-reduced ACPI has no fixed power button: a Generic Event
    // Device notifies one that is a device.
    let button = aml::Path::new("PWRB");
    dsdt.append_slice(&bytes(&aml::Device::new(
        "_SB_.PWRB".into(),
        vec![
            &aml::Name::new("_HID".into(), &aml::EISAName::new("PNP0C0C")),
            &aml::Name::new("_UID".into(), &aml::ZERO),
        ],
    )));
    let event = aml::Interrupt::new(true, true, false, false, A::MAP.power_button_irq);
    dsdt.append_slice(&bytes(&aml::Device::new(
        "_SB_.GED_".into(),
        vec![
            &aml::Name::new("_HID".into(), &"ACPI0013"),
            &aml::Name::new("_UID".into(), &aml::ZERO),
            &aml::Name::new("_CRS".into(), &aml::ResourceTemplate::new(vec![&event])),
            &aml::Method::new(
                "_EVT".into(),
                1,
                true,
                vec![&aml::Notify::new(&button, &BUTTON_PRESSED)],
            ),
        ],
    )));
    dsdt.append_slice(&A::devices(topology));
    dsdt
}

#[cfg(test)]
mod tests;
