//! The VM as JSON, which `omega-vmm --config` reads and `GET /v1/vm` gives, and
//! the device flags that describe the same tree.

use anyhow::{Context, Result, bail, ensure};
pub use pcie_link::Addr;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::hash::{BuildHasher, Hasher, RandomState};
use std::num::NonZeroU8;
use std::path::{Path, PathBuf};
use std::str::FromStr;

pub const DEFAULT_CMDLINE: &str = "console=ttyS0";
pub const DEFAULT_MEMORY: Size = Size(512 << 20);
pub const DEFAULT_CPUS: Cpus = Cpus::cores(NonZeroU8::MIN);

/// Serializes each type as the string its `Display` writes, and
/// deserializes it with its `FromStr`.
macro_rules! serde_string {
    ($($t:ty),*) => {$(
        impl Serialize for $t {
            fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.collect_str(self)
            }
        }

        impl<'de> Deserialize<'de> for $t {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                String::deserialize(d)?
                    .parse()
                    .map_err(serde::de::Error::custom)
            }
        }
    )*};
}

serde_string!(Cpus, CpuList, Mac, Size);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Vm {
    pub kernel: PathBuf,
    /// Archives the kernel unpacks in turn, later files replacing earlier.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub initramfs: Vec<PathBuf>,
    #[serde(default = "default_cmdline")]
    pub cmdline: String,
    #[serde(default = "default_memory")]
    pub memory: Size,
    /// Whether other processes can map the memory, which plugging in a
    /// device that does takes; it is so anyway if `pci` has one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shared_memory: bool,
    #[serde(default = "default_cpus")]
    pub cpus: Cpus,
    /// The NUMA nodes, node n at index n; none is one node with every CPU
    /// and all memory.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub numa: Vec<Node>,
    /// The IOMMU behind the root ports with `iommu`.
    #[serde(default, skip_serializing_if = "Iommu::is_default")]
    pub iommu: Iommu,
    /// Bus 0, after the host bridge and the virtio console, if any.
    #[serde(default)]
    pub pci: Vec<Device>,
}

fn default_cmdline() -> String {
    DEFAULT_CMDLINE.into()
}

const fn default_memory() -> Size {
    DEFAULT_MEMORY
}

const fn default_cpus() -> Cpus {
    DEFAULT_CPUS
}

impl Vm {
    pub fn load(path: &Path) -> Result<Self> {
        let at = || path.display().to_string();
        let text = std::fs::read_to_string(path).with_context(at)?;
        serde_json::from_str(&text).with_context(at)
    }
}

/// The IOMMU that translates DMA from below the root ports with `iommu`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum Iommu {
    /// A virtio-iommu on bus 0.
    #[default]
    Virtio,
    /// An Intel VT-d DMA remapping hardware unit.
    Intel,
}

impl Iommu {
    #[expect(
        clippy::trivially_copy_pass_by_ref,
        reason = "serde passes a reference"
    )]
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Device {
    RootPort(RootPort),
    Switch(Switch),
    PcieLink(PcieLink),
    VfioUser(VfioUser),
    Vfio(Vfio),
    Net(Net),
    Disk(Disk),
    Vsock(Vsock),
}

impl Device {
    /// The hot-plug ports of a root port or switch, by ID, each with what
    /// is in it; none for an endpoint.
    pub fn ports(&self) -> Vec<(String, Option<&Self>)> {
        match self {
            Self::RootPort(rp) => vec![(rp.id.clone(), rp.device.as_deref())],
            Self::Switch(s) => (s.ports.iter().enumerate())
                .map(|(n, d)| (port_id(&s.id, n), d.as_ref()))
                .collect(),
            Self::PcieLink(_)
            | Self::VfioUser(_)
            | Self::Vfio(_)
            | Self::Net(_)
            | Self::Disk(_)
            | Self::Vsock(_) => Vec::new(),
        }
    }

    /// Whether this or a device below it does its own DMA, for which it
    /// maps the guest's memory.
    pub fn maps_memory(&self) -> bool {
        matches!(self, Self::VfioUser(_) | Self::Vfio(_))
            || (self.ports().iter()).any(|(_, d)| d.is_some_and(Self::maps_memory))
    }
}

/// The ID of downstream port `n` of switch `switch`.
pub fn port_id(switch: &str, n: usize) -> String {
    format!("{switch}.{n}")
}

/// A hot-plug slot on a root bus: bus 0, or for a NUMA node other than 0,
/// that node's own host bridge.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootPort {
    pub id: String,
    /// The VM's IOMMU translates DMA from everything below.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub iommu: bool,
    /// The NUMA node of everything below.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub numa: u8,
    #[serde(default)]
    pub device: Option<Box<Device>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Switch {
    pub id: String,
    /// Downstream port n, the hot-plug slot `<id>.<n>`; None if empty.
    pub ports: Vec<Option<Device>>,
}

/// A device at the far end of a PCI Express link.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PcieLink {
    pub addr: Addr,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VfioUser {
    pub socket: PathBuf,
    /// One socket per SR-IOV VF.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub vfs: Vec<PathBuf>,
}

/// A function on this host, bound to vfio-pci.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Vfio {
    /// DOMAIN:BUS:DEVICE.FUNCTION.
    pub device: String,
}

/// virtio-net on a tap, one tap queue per queue pair.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Net {
    pub tap: String,
    /// Random if not given.
    #[serde(default)]
    pub mac: Option<Mac>,
    #[serde(default = "one")]
    pub queues: NonZeroU8,
}

/// virtio-blk on a file or block device.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Disk {
    pub path: PathBuf,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub readonly: bool,
    /// Past the host's page cache.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub direct: bool,
    /// One per vCPU, up to 16, if not given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queues: Option<NonZeroU8>,
    /// What the guest reads as its serial number, up to 20 bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial: Option<String>,
}

/// virtio-vsock, its host side on Unix sockets.
///
/// A host program reaches the guest's port P by writing `CONNECT P\n` to
/// `socket` and, once the guest accepts, reading `OK <host port>\n`; the
/// guest's connections to the host's port P go to `<socket>_P`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Vsock {
    /// The guest's context ID, 3 or more.
    pub cid: u32,
    pub socket: PathBuf,
}

const fn one() -> NonZeroU8 {
    NonZeroU8::MIN
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde passes a reference"
)]
const fn is_zero(n: &u8) -> bool {
    *n == 0
}

/// The vCPUs: sockets of dies of cores of threads.
///
/// vCPU n is thread n % threads of its core, the next vCPU the next thread
/// or core. Written as a count, of cores in one socket, or as
/// "sockets=2,dies=1,cores=4,threads=2", any of them 1 if not given.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cpus {
    pub sockets: NonZeroU8,
    pub dies: NonZeroU8,
    pub cores: NonZeroU8,
    pub threads: NonZeroU8,
}

impl Cpus {
    /// `n` cores of one thread, in one socket.
    pub const fn cores(n: NonZeroU8) -> Self {
        Self {
            sockets: NonZeroU8::MIN,
            dies: NonZeroU8::MIN,
            cores: n,
            threads: NonZeroU8::MIN,
        }
    }

    /// How many vCPUs there are.
    pub fn count(self) -> u8 {
        // FromStr makes sure the product fits.
        [self.sockets, self.dies, self.cores, self.threads]
            .iter()
            .map(|n| n.get())
            .product()
    }
}

const LEVELS: [&str; 4] = ["sockets", "dies", "cores", "threads"];

impl FromStr for Cpus {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        if let Ok(n) = s.parse() {
            return Ok(Self::cores(n));
        }
        let mut o = options(s, &LEVELS).context("cpus")?;
        let mut level = |key| -> Result<NonZeroU8> {
            o.remove(key)
                .map_or(Ok(NonZeroU8::MIN), str::parse)
                .with_context(|| format!("{key}= is 1 to 255"))
        };
        let cpus = Self {
            sockets: level("sockets")?,
            dies: level("dies")?,
            cores: level("cores")?,
            threads: level("threads")?,
        };
        let count = [cpus.sockets, cpus.dies, cpus.cores, cpus.threads]
            .iter()
            .try_fold(1_u8, |n, l| n.checked_mul(l.get()));
        ensure!(count.is_some(), "{s}: more than 255 CPUs");
        Ok(cpus)
    }
}

impl fmt::Display for Cpus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if *self == Self::cores(self.cores) {
            return write!(f, "{}", self.cores);
        }
        let levels = [self.sockets, self.dies, self.cores, self.threads];
        let given = LEVELS.iter().zip(levels);
        let given: Vec<String> = given
            .filter(|&(key, n)| n.get() > 1 || *key == "cores")
            .map(|(key, n)| format!("{key}={n}"))
            .collect();
        f.write_str(&given.join(","))
    }
}

/// A NUMA node: its vCPUs, its share of the memory, and its distance to
/// each node.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Node {
    #[serde(default, skip_serializing_if = "CpuList::is_empty")]
    pub cpus: CpuList,
    pub memory: Size,
    /// To node n at index n, 10 to itself; if not given, 10 to itself
    /// and 20 to the others.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub distances: Vec<u8>,
}

/// vCPU numbers, written as ranges and numbers joined by colons: "0-3:8".
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CpuList(pub Vec<u8>);

impl CpuList {
    pub const fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl FromStr for CpuList {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let mut cpus = Vec::new();
        for part in s.split(':').filter(|p| !p.is_empty()) {
            let n = |n: &str| n.parse::<u8>().with_context(|| format!("CPU {n:?}"));
            let (first, last) = match part.split_once('-') {
                Some((a, b)) => (n(a)?, n(b)?),
                None => (n(part)?, n(part)?),
            };
            ensure!(first <= last, "CPUs {part}: the range is backwards");
            cpus.extend(first..=last);
        }
        let mut sorted = cpus.clone();
        sorted.sort_unstable();
        sorted.dedup();
        ensure!(sorted.len() == cpus.len(), "CPUs {s}: one is given twice");
        Ok(Self(sorted))
    }
}

impl fmt::Display for CpuList {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut ranges: Vec<(u8, u8)> = Vec::new();
        for &n in &self.0 {
            match ranges.last_mut() {
                Some((_, last)) if last.checked_add(1) == Some(n) => *last = n,
                _ => ranges.push((n, n)),
            }
        }
        let ranges: Vec<String> = ranges
            .into_iter()
            .map(|(a, b)| {
                if a == b {
                    a.to_string()
                } else {
                    format!("{a}-{b}")
                }
            })
            .collect();
        f.write_str(&ranges.join(":"))
    }
}

/// `--numa cpus=0-3,memory=1G[,distances=10:20]`.
pub fn numa_node(s: &str) -> Result<Node> {
    let mut o = options(s, &["cpus", "memory", "distances"])?;
    let distances = o.remove("distances").map_or(Ok(Vec::new()), |d| {
        d.split(':')
            .map(|n| n.parse().with_context(|| format!("distance {n:?}")))
            .collect()
    })?;
    Ok(Node {
        cpus: o.remove("cpus").unwrap_or_default().parse()?,
        memory: required(&mut o, "memory")?.parse()?,
        distances,
    })
}

impl fmt::Display for Device {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RootPort(rp) => write!(f, "root port {}", rp.id),
            Self::Switch(s) => write!(f, "switch {}", s.id),
            Self::PcieLink(l) => write!(f, "PCIe link {}", l.addr),
            Self::VfioUser(v) => {
                write!(f, "vfio-user {}", v.socket.display())?;
                match v.vfs.len() {
                    0 => Ok(()),
                    1 => write!(f, " (1 VF)"),
                    n => write!(f, " ({n} VFs)"),
                }
            }
            Self::Vfio(v) => write!(f, "VFIO {}", v.device),
            Self::Net(n) => write!(f, "net on tap {}", n.tap),
            Self::Disk(d) => write!(f, "disk {}", d.path.display()),
            Self::Vsock(v) => write!(f, "vsock {}", v.socket.display()),
        }
    }
}

/// A port as `GET /v1/ports/{id}` gives it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub id: String,
    pub address: Option<String>,
    pub slot: u16,
    pub buses: Option<[u8; 2]>,
    pub state: State,
    pub device: Option<Device>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Empty,
    /// Powered, link up.
    On,
    /// Occupied, powered off.
    Off,
    /// Attention button pressed; the guest has yet to power the slot off.
    Ejecting,
}

impl fmt::Display for State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Empty => "empty",
            Self::On => "on",
            Self::Off => "off",
            Self::Ejecting => "ejecting",
        })
    }
}

/// An error a port can detect, to inject: one of the Correctable or
/// Uncorrectable Error Status bits of Advanced Error Reporting.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum PortError {
    ReceiverError,
    BadTlp,
    BadDllp,
    ReplayNumRollover,
    ReplayTimerTimeout,
    CorrectedInternalError,
    DataLinkProtocolError,
    /// The link went down unexpectedly; a downstream port's only.
    SurpriseDownError,
    PoisonedTlpReceived,
    FlowControlProtocolError,
    CompletionTimeout,
    CompleterAbort,
    UnexpectedCompletion,
    ReceiverOverflow,
    MalformedTlp,
    UnsupportedRequestError,
    /// A downstream port's only.
    AcsViolation,
    UncorrectableInternalError,
}

impl PortError {
    /// Each, in order.
    pub const ALL: [Self; 18] = [
        Self::ReceiverError,
        Self::BadTlp,
        Self::BadDllp,
        Self::ReplayNumRollover,
        Self::ReplayTimerTimeout,
        Self::CorrectedInternalError,
        Self::DataLinkProtocolError,
        Self::SurpriseDownError,
        Self::PoisonedTlpReceived,
        Self::FlowControlProtocolError,
        Self::CompletionTimeout,
        Self::CompleterAbort,
        Self::UnexpectedCompletion,
        Self::ReceiverOverflow,
        Self::MalformedTlp,
        Self::UnsupportedRequestError,
        Self::AcsViolation,
        Self::UncorrectableInternalError,
    ];
}

impl fmt::Display for PortError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = clap::ValueEnum::to_possible_value(self).expect("every error has a name");
        f.write_str(name.get_name())
    }
}

/// Where a console goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConsoleOutput {
    /// stdin and stdout.
    Tty,
    File(PathBuf),
    Off,
}

impl FromStr for ConsoleOutput {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "tty" => Ok(Self::Tty),
            "off" => Ok(Self::Off),
            _ => match s.strip_prefix("file=") {
                Some(path) if !path.is_empty() => Ok(Self::File(path.into())),
                _ => Err("expected tty, file=PATH or off".into()),
            },
        }
    }
}

/// A MAC address, written as six hex bytes: "52:54:00:12:34:56".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mac(pub [u8; 6]);

impl Mac {
    /// A random unicast address, locally administered.
    pub fn random() -> Self {
        // A hasher's keys are random.
        let bits = RandomState::new().build_hasher().finish().to_le_bytes();
        let mut mac = [0; 6];
        mac.copy_from_slice(&bits[..6]);
        mac[0] = mac[0] & 0xfc | 0x02;
        Self(mac)
    }
}

impl FromStr for Mac {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let bytes: Vec<u8> = s
            .split(':')
            .map(|b| u8::from_str_radix(b, 16))
            .collect::<Result<_, _>>()
            .with_context(|| format!("MAC address {s:?}"))?;
        let bytes = bytes.try_into().ok();
        Ok(Self(bytes.with_context(|| {
            format!("MAC address {s:?} is not 6 bytes")
        })?))
    }
}

impl fmt::Display for Mac {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let bytes: Vec<String> = self.0.iter().map(|b| format!("{b:02x}")).collect();
        f.write_str(&bytes.join(":"))
    }
}

/// A byte count, written with an optional K, M or G suffix: "512M".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Size(pub u64);

const UNITS: [(u32, char); 3] = [(30, 'G'), (20, 'M'), (10, 'K')];

impl FromStr for Size {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let (n, shift) = UNITS
            .into_iter()
            .find_map(|(shift, u)| Some((s.strip_suffix([u, u.to_ascii_lowercase()])?, shift)))
            .unwrap_or((s, 0));
        let n: u64 = n.parse().with_context(|| format!("size {s:?}"))?;
        let bytes = n.checked_shl(shift).filter(|b| b >> shift == n);
        Ok(Self(
            bytes.with_context(|| format!("size {s:?} overflows"))?,
        ))
    }
}

impl fmt::Display for Size {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let n = self.0;
        match UNITS
            .into_iter()
            .find(|(shift, _)| n != 0 && n.trailing_zeros() >= *shift)
        {
            Some((shift, unit)) => write!(f, "{}{unit}", n >> shift),
            None => write!(f, "{n}"),
        }
    }
}

/// A device as a flag gives it, and the port it goes in.
#[derive(Clone, Debug)]
pub struct Placed {
    bus: Option<String>,
    device: Device,
}

impl Placed {
    /// In the port `options` names with `bus=`, if any.
    fn new(device: Device, options: &mut BTreeMap<&str, &str>) -> Self {
        let bus = options.remove("bus").map(String::from);
        Self { bus, device }
    }
}

/// Devices as flags, each in the port its `bus=` names.
#[derive(clap::Args, Clone, Debug, Default)]
pub struct Devices {
    /// A root port, a hot-plug slot: on bus 0, where root ports come
    /// first, or on NUMA node N's own host bridge. With iommu=on, the
    /// IOMMU --iommu names translates DMA from below it.
    #[arg(
        long = "root-port",
        value_name = "id=ID[,iommu=on][,numa=N]",
        value_parser = root_port
    )]
    root_ports: Vec<Placed>,
    /// A switch, whose downstream ports ID.0 to ID.<N-1> are hot-plug slots.
    #[arg(long = "switch", value_name = "id=ID,bus=PORT,ports=N", value_parser = switch)]
    switches: Vec<Placed>,
    /// A device at the far end of a PCI Express link, on unix:PATH or
    /// tcp:HOST:PORT; a link goes in a port.
    #[arg(long = "pcie-link", value_name = "addr=ADDR[,bus=PORT]", value_parser = pcie_link)]
    pcie_link: Vec<Placed>,
    /// A device served over vfio-user, with one socket per SR-IOV VF.
    #[arg(
        long = "vfio-user",
        value_name = "socket=PATH[,bus=PORT][,vfs=PATH:...]",
        value_parser = vfio_user
    )]
    vfio_user: Vec<Placed>,
    /// A function on this host, bound to vfio-pci, without its VFs.
    #[arg(long = "vfio", value_name = "device=BDF[,bus=PORT]", value_parser = vfio)]
    vfio: Vec<Placed>,
    /// virtio-net on a tap; more than one queue pair needs a multi-queue tap.
    #[arg(
        long = "net",
        value_name = "tap=NAME[,mac=MAC][,queues=N][,bus=PORT]",
        value_parser = net
    )]
    net: Vec<Placed>,
    /// virtio-blk on a file or block device.
    #[arg(
        long = "disk",
        value_name = "path=PATH[,readonly=on][,direct=on][,queues=N][,serial=TEXT][,bus=PORT]",
        value_parser = disk
    )]
    disk: Vec<Placed>,
    /// virtio-vsock: the guest at CID, the host on Unix sockets at PATH.
    #[arg(long = "vsock", value_name = "cid=CID,socket=PATH[,bus=PORT]", value_parser = vsock)]
    vsock: Vec<Placed>,
}

impl Devices {
    /// The trees the flags describe: the devices without `bus=`, with
    /// everything below them.
    pub fn assemble(self) -> Result<Vec<Device>> {
        let mut below = BTreeMap::new();
        let mut roots = Vec::new();
        let all = self.root_ports.into_iter().chain(self.switches);
        let endpoints = (self
            .pcie_link
            .into_iter()
            .chain(self.vfio_user)
            .chain(self.vfio))
        .chain(self.net)
        .chain(self.disk)
        .chain(self.vsock);
        for Placed { bus, device } in all.chain(endpoints) {
            match bus {
                None => roots.push(device),
                Some(port) => {
                    if let Some(other) = below.insert(port.clone(), device) {
                        bail!("{port} has two devices, one of them {other}");
                    }
                }
            }
        }
        let roots = roots.into_iter().map(|d| fill(d, &mut below)).collect();
        if let Some((port, device)) = below.into_iter().next() {
            bail!("{device}: no port {port}");
        }
        Ok(roots)
    }

    /// The one tree the flags describe, for a slot.
    pub fn subtree(self) -> Result<Device> {
        let mut roots = self.assemble()?;
        ensure!(
            roots.len() == 1,
            "give one device without bus=, the one in the slot"
        );
        Ok(roots.remove(0))
    }
}

fn fill(mut device: Device, below: &mut BTreeMap<String, Device>) -> Device {
    let mut take = |port: &str| below.remove(port).map(|d| fill(d, below));
    if let Device::RootPort(rp) = &mut device {
        rp.device = take(&rp.id).map(Box::new);
    } else if let Device::Switch(s) = &mut device {
        for (n, slot) in s.ports.iter_mut().enumerate() {
            *slot = take(&port_id(&s.id, n));
        }
    }
    device
}

/// `key=value,...` with only `keys`.
fn options<'a>(s: &'a str, keys: &[&str]) -> Result<BTreeMap<&'a str, &'a str>> {
    let mut out = BTreeMap::new();
    for part in s.split(',') {
        let (k, v) = part
            .split_once('=')
            .with_context(|| format!("{part:?} is not KEY=VALUE"))?;
        ensure!(
            keys.contains(&k),
            "unknown option {k:?}; expected {}",
            keys.join(", ")
        );
        ensure!(out.insert(k, v).is_none(), "{k} is given twice");
    }
    Ok(out)
}

fn required(options: &mut BTreeMap<&str, &str>, key: &str) -> Result<String> {
    let value = options.remove(key).filter(|v| !v.is_empty());
    value
        .map(String::from)
        .with_context(|| format!("{key}= is required"))
}

fn root_port(s: &str) -> Result<Placed> {
    let mut o = options(s, &["id", "iommu", "numa"])?;
    let numa = o.remove("numa").map_or(Ok(0), str::parse);
    let device = Device::RootPort(RootPort {
        id: required(&mut o, "id")?,
        iommu: on_off(&mut o, "iommu")?,
        numa: numa.context("numa=")?,
        device: None,
    });
    Ok(Placed::new(device, &mut o))
}

fn on_off(options: &mut BTreeMap<&str, &str>, key: &str) -> Result<bool> {
    match options.remove(key) {
        None | Some("off") => Ok(false),
        Some("on") => Ok(true),
        Some(v) => bail!("{key}={v}: expected on or off"),
    }
}

fn switch(s: &str) -> Result<Placed> {
    let mut o = options(s, &["id", "bus", "ports"])?;
    let ports: usize = required(&mut o, "ports")?.parse().context("ports=")?;
    let device = Device::Switch(Switch {
        id: required(&mut o, "id")?,
        ports: vec![None; ports],
    });
    Ok(Placed::new(device, &mut o))
}

fn pcie_link(s: &str) -> Result<Placed> {
    let mut o = options(s, &["addr", "bus"])?;
    let addr = required(&mut o, "addr")?;
    let device = Device::PcieLink(PcieLink {
        addr: addr.parse().map_err(anyhow::Error::msg)?,
    });
    Ok(Placed::new(device, &mut o))
}

fn vfio_user(s: &str) -> Result<Placed> {
    let mut o = options(s, &["socket", "bus", "vfs"])?;
    let vfs = o
        .remove("vfs")
        .map_or(Vec::new(), |v| v.split(':').map(PathBuf::from).collect());
    let device = Device::VfioUser(VfioUser {
        socket: required(&mut o, "socket")?.into(),
        vfs,
    });
    Ok(Placed::new(device, &mut o))
}

fn vfio(s: &str) -> Result<Placed> {
    let mut o = options(s, &["device", "bus"])?;
    let device = Device::Vfio(Vfio {
        device: required(&mut o, "device")?,
    });
    Ok(Placed::new(device, &mut o))
}

fn queues(options: &mut BTreeMap<&str, &str>) -> Result<Option<NonZeroU8>> {
    let queues = options.remove("queues").map(str::parse);
    queues.transpose().context("queues=")
}

fn net(s: &str) -> Result<Placed> {
    let mut o = options(s, &["tap", "mac", "queues", "bus"])?;
    let device = Device::Net(Net {
        tap: required(&mut o, "tap")?,
        mac: o.remove("mac").map(str::parse).transpose()?,
        queues: queues(&mut o)?.unwrap_or(NonZeroU8::MIN),
    });
    Ok(Placed::new(device, &mut o))
}

fn disk(s: &str) -> Result<Placed> {
    let mut o = options(
        s,
        &["path", "readonly", "direct", "queues", "serial", "bus"],
    )?;
    let device = Device::Disk(Disk {
        path: required(&mut o, "path")?.into(),
        readonly: on_off(&mut o, "readonly")?,
        direct: on_off(&mut o, "direct")?,
        queues: queues(&mut o)?,
        serial: o.remove("serial").map(String::from),
    });
    Ok(Placed::new(device, &mut o))
}

fn vsock(s: &str) -> Result<Placed> {
    let mut o = options(s, &["cid", "socket", "bus"])?;
    let device = Device::Vsock(Vsock {
        cid: required(&mut o, "cid")?.parse().context("cid=")?,
        socket: required(&mut o, "socket")?.into(),
    });
    Ok(Placed::new(device, &mut o))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    #[command(no_binary_name = true)]
    struct Flags {
        #[command(flatten)]
        devices: Devices,
    }

    fn assemble(args: &str) -> Result<Vec<Device>> {
        let flags = Flags::try_parse_from(args.split_whitespace())?;
        flags.devices.assemble()
    }

    fn vfio(socket: &str) -> Device {
        Device::VfioUser(VfioUser {
            socket: socket.into(),
            vfs: Vec::new(),
        })
    }

    #[test]
    fn sizes() {
        assert_eq!("512M".parse::<Size>().unwrap(), Size(512 << 20));
        assert_eq!("2G".parse::<Size>().unwrap(), Size(2 << 30));
        assert_eq!("4096".parse::<Size>().unwrap(), Size(4096));
        assert!("12Q".parse::<Size>().is_err());
        assert!("99999999999G".parse::<Size>().is_err());
        assert_eq!(Size(512 << 20).to_string(), "512M");
        assert_eq!(Size(3 << 30).to_string(), "3G");
        assert_eq!(Size(1536).to_string(), "1536");
    }

    #[test]
    fn flags_assemble_a_tree() {
        let pci = assemble(
            "--root-port id=rp0 --root-port id=rp1 \
             --vfio-user socket=pf.sock,bus=sw0.0,vfs=vf0.sock:vf1.sock \
             --switch id=sw0,bus=rp0,ports=2 \
             --vfio-user socket=ep.sock",
        )
        .unwrap();
        let pf = Device::VfioUser(VfioUser {
            socket: "pf.sock".into(),
            vfs: vec!["vf0.sock".into(), "vf1.sock".into()],
        });
        let sw = Device::Switch(Switch {
            id: "sw0".into(),
            ports: vec![Some(pf), None],
        });
        let rp = |id: &str, device: Option<Device>| {
            Device::RootPort(RootPort {
                id: id.into(),
                iommu: false,
                numa: 0,
                device: device.map(Box::new),
            })
        };
        assert_eq!(pci, [rp("rp0", Some(sw)), rp("rp1", None), vfio("ep.sock")]);
    }

    #[test]
    fn flags_must_fit_together() {
        let err = |args| assemble(args).unwrap_err().to_string();
        assert_eq!(
            err("--root-port id=rp0 --vfio-user socket=a,bus=rp1"),
            "vfio-user a: no port rp1"
        );
        assert!(err("--vfio-user socket=a,bus=p --vfio-user socket=b,bus=p").contains("p has two"));
        assert!(err("--switch id=s,ports=2,port=1").contains("unknown option \"port\""));
        assert!(err("--switch id=s").contains("ports= is required"));
        assert!(err("--vfio-user bus=x").contains("socket= is required"));
    }

    #[test]
    fn vfio_flags() {
        let pci = assemble("--root-port id=rp0 --vfio device=0000:01:00.0,bus=rp0").unwrap();
        let host = Device::Vfio(Vfio {
            device: "0000:01:00.0".into(),
        });
        let json = serde_json::to_string(&host).unwrap();
        assert_eq!(json, r#"{"type":"vfio","device":"0000:01:00.0"}"#);
        let Device::RootPort(rp) = &pci[0] else {
            panic!("{pci:?}");
        };
        assert_eq!(rp.device.as_deref(), Some(&host));
    }

    #[test]
    fn pcie_link_flags() {
        let pci = assemble(
            "--root-port id=rp0 --root-port id=rp1 \
             --pcie-link addr=unix:/tmp/a.sock,bus=rp0 --pcie-link addr=tcp:localhost:5000,bus=rp1",
        )
        .unwrap();
        let ports: Vec<_> = pci
            .iter()
            .map(|d| {
                let Device::RootPort(RootPort {
                    device: Some(d), ..
                }) = d
                else {
                    panic!("{d}");
                };
                d.to_string()
            })
            .collect();
        assert_eq!(
            ports,
            ["PCIe link unix:/tmp/a.sock", "PCIe link tcp:localhost:5000"]
        );
        let json = serde_json::to_string(&pci).unwrap();
        assert!(
            json.contains(r#"{"type":"pcie_link","addr":"unix:/tmp/a.sock"}"#),
            "{json}"
        );
        assert_eq!(serde_json::from_str::<Vec<Device>>(&json).unwrap(), pci);
        assert!(assemble("--root-port id=rp0 --pcie-link addr=/a,bus=rp0").is_err());
    }

    #[test]
    fn a_subtree_has_one_root() {
        let flags = Flags::try_parse_from(
            "--switch id=sw1,ports=2 --vfio-user socket=a,bus=sw1.1".split(' '),
        )
        .unwrap();
        let Device::Switch(s) = flags.devices.subtree().unwrap() else {
            panic!();
        };
        assert_eq!(s.ports, [None, Some(vfio("a"))]);
        let two = Flags::try_parse_from("--vfio-user socket=a --vfio-user socket=b".split(' '));
        assert!(two.unwrap().devices.subtree().is_err());
    }

    #[test]
    fn virtio_flags() {
        let pci = assemble(
            "--root-port id=rp0 --net tap=t0,mac=52:54:00:00:00:01,queues=2,bus=rp0 \
             --disk path=d.img,readonly=on,direct=on,serial=0001 --vsock cid=3,socket=v.sock",
        )
        .unwrap();
        let net = Device::Net(Net {
            tap: "t0".into(),
            mac: Some(Mac([0x52, 0x54, 0, 0, 0, 1])),
            queues: NonZeroU8::new(2).unwrap(),
        });
        let disk = Device::Disk(Disk {
            path: "d.img".into(),
            readonly: true,
            direct: true,
            queues: None,
            serial: Some("0001".into()),
        });
        let rp = Device::RootPort(RootPort {
            id: "rp0".into(),
            iommu: false,
            numa: 0,
            device: Some(Box::new(net)),
        });
        let vsock = Device::Vsock(Vsock {
            cid: 3,
            socket: "v.sock".into(),
        });
        assert_eq!(pci, [rp, disk, vsock]);
        assert!(assemble("--net tap=t,mac=52:54").is_err());
        assert!(assemble("--disk path=d,readonly=yes").is_err());
        assert!(assemble("--vsock cid=x,socket=v").is_err());
        assert!(assemble("--vsock cid=3").is_err());
        let json = serde_json::to_string(&pci).unwrap();
        assert!(json.contains(r#""mac":"52:54:00:00:00:01""#), "{json}");
        assert_eq!(serde_json::from_str::<Vec<Device>>(&json).unwrap(), pci);
    }

    #[test]
    fn iommu_flag() {
        let pci = assemble("--root-port id=rp0,iommu=on --root-port id=rp1,iommu=off").unwrap();
        let iommu: Vec<bool> = pci
            .iter()
            .map(|d| matches!(d, Device::RootPort(rp) if rp.iommu))
            .collect();
        assert_eq!(iommu, [true, false]);
        let json = serde_json::to_string(&pci).unwrap();
        assert_eq!(json.matches("iommu").count(), 1, "{json}");
        assert_eq!(serde_json::from_str::<Vec<Device>>(&json).unwrap(), pci);
        assert!(assemble("--root-port id=rp0,iommu=yes").is_err());
    }

    #[test]
    fn json_round_trips() {
        let vm: Vm = serde_json::from_str(
            r#"{
                "kernel": "vmlinuz",
                "memory": "1G",
                "shared_memory": true,
                "pci": [
                    {"type": "root_port", "id": "rp0", "device":
                        {"type": "switch", "id": "sw0", "ports": [
                            {"type": "vfio_user", "socket": "pf.sock", "vfs": ["vf0.sock"]},
                            null
                        ]}},
                    {"type": "root_port", "id": "rp1"}
                ]
            }"#,
        )
        .unwrap();
        assert_eq!(
            (vm.memory, vm.cpus, vm.cmdline.as_str()),
            (Size(1 << 30), DEFAULT_CPUS, "console=ttyS0")
        );
        let text = serde_json::to_string(&vm).unwrap();
        assert!(text.contains(r#""memory":"1G""#));
        assert_eq!(serde_json::from_str::<Vm>(&text).unwrap(), vm);
    }

    #[test]
    fn cpus() {
        let n = |n| NonZeroU8::new(n).unwrap();
        assert_eq!("4".parse::<Cpus>().unwrap(), Cpus::cores(n(4)));
        let smt = "sockets=2,cores=3,threads=2".parse::<Cpus>().unwrap();
        assert_eq!(
            (smt.sockets, smt.dies, smt.cores, smt.threads),
            (n(2), n(1), n(3), n(2))
        );
        assert_eq!(smt.count(), 12);
        assert_eq!(smt.to_string(), "sockets=2,cores=3,threads=2");
        assert_eq!(Cpus::cores(n(4)).to_string(), "4");
        assert_eq!(
            "threads=2".parse::<Cpus>().unwrap().to_string(),
            "cores=1,threads=2"
        );
        assert!("0".parse::<Cpus>().is_err());
        assert!("sockets=16,cores=16".parse::<Cpus>().is_err());
        assert!("sockets=2,cpus=4".parse::<Cpus>().is_err());
        let json = serde_json::to_string(&smt).unwrap();
        assert_eq!(serde_json::from_str::<Cpus>(&json).unwrap(), smt);
    }

    #[test]
    fn cpu_lists() {
        let list = |s: &str| s.parse::<CpuList>().map(|c| c.0);
        assert_eq!(list("0-3:8").unwrap(), [0, 1, 2, 3, 8]);
        assert_eq!(list("5:1-2").unwrap(), [1, 2, 5]);
        assert!(list("").unwrap().is_empty());
        assert!(list("3-1").is_err());
        assert!(list("0-2:2").is_err());
        assert_eq!(CpuList(vec![0, 1, 2, 4, 6, 7]).to_string(), "0-2:4:6-7");
    }

    #[test]
    fn numa_nodes() {
        let node = numa_node("cpus=0-1,memory=1G,distances=10:21").unwrap();
        assert_eq!(
            node,
            Node {
                cpus: CpuList(vec![0, 1]),
                memory: Size(1 << 30),
                distances: vec![10, 21],
            }
        );
        let json = serde_json::to_string(&node).unwrap();
        assert_eq!(json, r#"{"cpus":"0-1","memory":"1G","distances":[10,21]}"#);
        assert!(numa_node("cpus=0").is_err());
        assert_eq!(numa_node("memory=0").unwrap().cpus, CpuList::default());
        let pci = assemble("--root-port id=rp0,numa=1").unwrap();
        assert!(matches!(&pci[0], Device::RootPort(rp) if rp.numa == 1));
        assert!(serde_json::to_string(&pci).unwrap().contains(r#""numa":1"#));
    }

    #[test]
    fn json_rejects_unknown_fields() {
        let bad = |s: &str| serde_json::from_str::<Vm>(s).is_err();
        assert!(bad(r#"{"kernel": "k", "colour": "red"}"#));
        assert!(bad(
            r#"{"kernel": "k", "pci": [{"type": "vfio_user", "sock": "a"}]}"#
        ));
        assert!(bad(r#"{"kernel": "k", "pci": [{"type": "bridge"}]}"#));
    }
}
