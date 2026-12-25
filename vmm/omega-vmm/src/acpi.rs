//! Hardware-reduced ACPI: the PCI Express host bridges and their ECAM, the
//! local APICs and IO-APIC, COM1, the sleep and reset registers, the NUMA
//! nodes of CPUs, memory and host bridges, and the IOMMU's place in the
//! hierarchy.

use crate::devices::acpi::{RESET_VALUE, S5};
use crate::layout::{
    ACPI, ACPI_SHUTDOWN, COM1, COM1_IRQ, ECAM, IOAPIC, LAPIC, MMIO32, POWER_BUTTON_IRQ, VTD,
};
use crate::numa::Node;
use crate::topology::Topology;
use acpi_tables::aml::{self, AddressSpace, AddressSpaceCacheable};
use acpi_tables::fadt::{FADTBuilder, Flags};
use acpi_tables::gas::{AccessSize, AddressSpace as Space, GAS};
use acpi_tables::madt::{
    EnabledStatus, IoApic, LocalInterruptController, MADT, ProcessorLocalApic,
};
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

const OEM: [u8; 6] = *b"OMEGA ";
const TABLE: [u8; 8] = *b"OMEGAVMM";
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
const NO_VGA: u16 = 1 << 2;
const NO_CMOS_RTC: u16 = 1 << 5;

/// What the tables describe.
pub(crate) struct Platform<'a> {
    pub topology: Topology,
    /// Empty for a VM without NUMA nodes, which has no SRAT or SLIT.
    pub numa: &'a [Node],
    /// Each host bridge's NUMA node and buses, host bridge 0's first.
    pub host_bridges: Vec<(u8, RangeInclusive<u8>)>,
    pub mmio64: Range<u64>,
    pub iommu: Option<Iommu>,
}

/// An IOMMU, and what it translates.
pub(crate) enum Iommu {
    /// A virtio-iommu's address, and the buses whose requests it
    /// translates.
    Virtio(Bdf, Vec<RangeInclusive<u8>>),
    /// The root ports whose requests the VT-d remapping unit translates.
    Intel(Vec<Bdf>),
}

/// Writes the tables; returns the RSDP's address.
pub(crate) fn write(mem: &GuestMemoryMmap, p: Platform<'_>) -> Result<u64> {
    let mut tables = Tables {
        mem,
        next: ACPI.start,
    };
    let rsdp_at = tables.reserve(Rsdp::len());
    let numa = !p.numa.is_empty();
    let dsdt = tables.put(dsdt(&p.host_bridges, &p.mmio64, numa).as_slice())?;

    let mut fadt = FADTBuilder::new(OEM, TABLE, 1)
        .flag(Flags::HwReducedAcpi)
        .flag(Flags::ResetRegSup)
        .dsdt_64(dsdt);
    fadt.iapc_boot_arch = (NO_VGA | NO_CMOS_RTC).into();
    let [sleep_control, sleep_status, reset] = [0, 1, 2].map(|n| ACPI_SHUTDOWN.start + n);
    fadt.sleep_control_reg = io_register(sleep_control);
    fadt.sleep_status_reg = io_register(sleep_status);
    fadt.reset_reg = io_register(reset);
    fadt.reset_value = RESET_VALUE;
    let fadt = tables.put(&bytes(&fadt.finalize()))?;

    let mut madt = MADT::new(
        OEM,
        TABLE,
        1,
        LocalInterruptController::Address(LAPIC as u32),
    );
    for n in 0..p.topology.count() {
        let apic = p.topology.apic_id(n);
        madt.add_structure(ProcessorLocalApic::new(n, apic, EnabledStatus::Enabled));
    }
    madt.add_structure(IoApic::new(0, IOAPIC as u32, 0));
    let madt = tables.put(&bytes(&madt))?;

    let mut mcfg = MCFG::new(OEM, TABLE, 1);
    mcfg.add_ecam(ECAM.start, 0, 0, 255);
    let mcfg = tables.put(&bytes(&mcfg))?;

    let mut xsdt = XSDT::new(OEM, TABLE, 1);
    for t in [fadt, madt, mcfg] {
        xsdt.add_entry(t);
    }
    if numa {
        xsdt.add_entry(tables.put(srat(&p.topology, p.numa).as_slice())?);
        xsdt.add_entry(tables.put(slit(p.numa).as_slice())?);
    }
    match p.iommu {
        Some(Iommu::Virtio(at, buses)) => {
            xsdt.add_entry(tables.put(&bytes(&viot_table(at, buses)))?);
        }
        Some(Iommu::Intel(ports)) => xsdt.add_entry(tables.put(dmar(&ports).as_slice())?),
        None => {}
    }
    let xsdt = tables.put(&bytes(&xsdt))?;
    mem.write_slice(&bytes(&Rsdp::new(OEM, xsdt)), GuestAddress(rsdp_at))?;
    Ok(rsdp_at)
}

struct Tables<'a> {
    mem: &'a GuestMemoryMmap,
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
        ensure!(self.next <= ACPI.end, "ACPI tables overflow");
        self.mem.write_slice(data, GuestAddress(at))?;
        Ok(at)
    }
}

fn bytes(t: &dyn Aml) -> Vec<u8> {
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

/// One remapping unit, at `VTD`, for what is below `ports`.
/// The remapping unit for the devices below `ports`, which may use
/// Address Translation Services.
fn dmar(ports: &[Bdf]) -> Sdt {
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
    drhd.extend(VTD.start.to_le_bytes());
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

fn io_register(port: u16) -> GAS {
    GAS::new(Space::SystemIo, 8, 0, AccessSize::ByteAccess, port.into())
}

/// Each vCPU's and each piece of RAM's node.
fn srat(topology: &Topology, nodes: &[Node]) -> Sdt {
    const ENABLED: u32 = 1;
    let mut srat = Sdt::new(*b"SRAT", 48, 3, OEM, TABLE, 1);
    srat.write_u32(36, 1);
    for (domain, node) in (0_u32..).zip(nodes) {
        let [d0, d1, d2, d3] = domain.to_le_bytes();
        for &cpu in &node.cpus {
            // Processor Local APIC Affinity.
            let mut apic = vec![0, 16, d0, topology.apic_id(cpu)];
            apic.extend(ENABLED.to_le_bytes());
            apic.extend([0, d1, d2, d3]);
            apic.extend(0_u32.to_le_bytes());
            srat.append_slice(&apic);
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

fn dsdt(host_bridges: &[(u8, RangeInclusive<u8>)], mmio64: &Range<u64>, numa: bool) -> Sdt {
    let mut dsdt = Sdt::new(*b"DSDT", 36, 6, OEM, TABLE, 1);
    for (i, (node, buses)) in host_bridges.iter().enumerate() {
        let n = host_bridges.len();
        let (mmio32, mmio64) = (share(&MMIO32, i, n), share(mmio64, i, n));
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
        let cf8 = aml::IO::new(0xcf8, 0xcf8, 1, 8);
        let mut crs: Vec<&dyn Aml> = vec![&bus_numbers, &mmio32, &mmio64];
        if i == 0 {
            crs.insert(1, &cf8);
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
        let mut body: Vec<&dyn Aml> = vec![&hid, &cid, &uid, &seg, &bbn, &crs, &osc];
        if numa {
            body.push(&pxm);
        }
        let path = format!("_SB_.PC{i:02X}");
        dsdt.append_slice(&bytes(&aml::Device::new(path.as_str().into(), body)));
    }
    let ecam = aml::Memory32Fixed::new(false, ECAM.start as u32, (ECAM.end - ECAM.start) as u32);
    dsdt.append_slice(&bytes(&aml::Device::new(
        "_SB_.MRES".into(),
        vec![
            &aml::Name::new("_HID".into(), &aml::EISAName::new("PNP0C02")),
            &aml::Name::new("_UID".into(), &aml::ONE),
            &aml::Name::new("_CRS".into(), &aml::ResourceTemplate::new(vec![&ecam])),
        ],
    )));
    let com1 = aml::IO::new(COM1.start, COM1.start, 1, (COM1.end - COM1.start) as u8);
    let com1_irq = aml::Interrupt::new(true, true, false, false, COM1_IRQ);
    dsdt.append_slice(&bytes(&aml::Device::new(
        "_SB_.COM1".into(),
        vec![
            &aml::Name::new("_HID".into(), &aml::EISAName::new("PNP0501")),
            &aml::Name::new("_UID".into(), &aml::ZERO),
            &aml::Name::new(
                "_CRS".into(),
                &aml::ResourceTemplate::new(vec![&com1, &com1_irq]),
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
    let event = aml::Interrupt::new(true, true, false, false, POWER_BUTTON_IRQ);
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
    let s5 = S5;
    dsdt.append_slice(&bytes(&aml::Name::new(
        "_S5_".into(),
        &aml::Package::new(vec![&s5, &s5]),
    )));
    dsdt
}
