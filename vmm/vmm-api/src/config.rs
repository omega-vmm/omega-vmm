//! The VM as JSON, which `vmm --config` reads and `GET /v1/vm` gives, and
//! the device flags that describe the same tree.

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::num::NonZeroU8;
use std::path::{Path, PathBuf};
use std::str::FromStr;

pub const DEFAULT_CMDLINE: &str = "console=hvc0";
pub const DEFAULT_MEMORY: Size = Size(512 << 20);
pub const DEFAULT_CPUS: NonZeroU8 = NonZeroU8::MIN;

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
    #[serde(default = "default_cpus")]
    pub cpus: NonZeroU8,
    /// Bus 0, after the host bridge and the console.
    #[serde(default)]
    pub pci: Vec<Device>,
}

fn default_cmdline() -> String {
    DEFAULT_CMDLINE.into()
}

fn default_memory() -> Size {
    DEFAULT_MEMORY
}

fn default_cpus() -> NonZeroU8 {
    DEFAULT_CPUS
}

impl Vm {
    pub fn load(path: &Path) -> Result<Self> {
        let at = || path.display().to_string();
        let text = std::fs::read_to_string(path).with_context(at)?;
        serde_json::from_str(&text).with_context(at)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Device {
    RootPort(RootPort),
    Switch(Switch),
    VfioUser(VfioUser),
}

/// A hot-plug slot on bus 0.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootPort {
    pub id: String,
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VfioUser {
    pub socket: PathBuf,
    /// One socket per SR-IOV VF.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub vfs: Vec<PathBuf>,
}

impl fmt::Display for Device {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Device::RootPort(rp) => write!(f, "root port {}", rp.id),
            Device::Switch(s) => write!(f, "switch {}", s.id),
            Device::VfioUser(v) => {
                write!(f, "vfio-user {}", v.socket.display())?;
                match v.vfs.len() {
                    0 => Ok(()),
                    1 => write!(f, " (1 VF)"),
                    n => write!(f, " ({n} VFs)"),
                }
            }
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
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self {
            State::Empty => "empty",
            State::On => "on",
            State::Off => "off",
            State::Ejecting => "ejecting",
        })
    }
}

/// Where the virtio console goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConsoleTo {
    /// stdin and stdout.
    Tty,
    File(PathBuf),
    Off,
}

impl FromStr for ConsoleTo {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "tty" => Ok(ConsoleTo::Tty),
            "off" => Ok(ConsoleTo::Off),
            _ => match s.strip_prefix("file=") {
                Some(path) if !path.is_empty() => Ok(ConsoleTo::File(path.into())),
                _ => Err("expected tty, file=PATH or off".into()),
            },
        }
    }
}

/// A byte count, written with an optional K, M or G suffix: "512M".
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Size(pub u64);

impl FromStr for Size {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let (n, shift) = match s.char_indices().last() {
            Some((i, 'K' | 'k')) => (&s[..i], 10),
            Some((i, 'M' | 'm')) => (&s[..i], 20),
            Some((i, 'G' | 'g')) => (&s[..i], 30),
            _ => (s, 0),
        };
        let n: u64 = n.parse().with_context(|| format!("size {s:?}"))?;
        let bytes = n.checked_shl(shift).filter(|b| b >> shift == n);
        Ok(Size(
            bytes.with_context(|| format!("size {s:?} overflows"))?,
        ))
    }
}

impl fmt::Display for Size {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let n = self.0;
        match [(30, 'G'), (20, 'M'), (10, 'K')]
            .into_iter()
            .find(|(shift, _)| n != 0 && n.trailing_zeros() >= *shift)
        {
            Some((shift, unit)) => write!(f, "{}{unit}", n >> shift),
            None => write!(f, "{n}"),
        }
    }
}

impl TryFrom<String> for Size {
    type Error = anyhow::Error;

    fn try_from(s: String) -> Result<Self> {
        s.parse()
    }
}

impl From<Size> for String {
    fn from(s: Size) -> String {
        s.to_string()
    }
}

/// A device as a flag gives it, and the port it goes in.
#[derive(Clone, Debug)]
pub struct Placed {
    bus: Option<String>,
    device: Device,
}

/// Devices as flags, each in the port its `bus=` names.
#[derive(clap::Args, Clone, Debug, Default)]
pub struct Devices {
    /// A root port on bus 0, a hot-plug slot. Root ports come first on bus 0.
    #[arg(long = "root-port", value_name = "id=ID", value_parser = root_port)]
    root_ports: Vec<Placed>,
    /// A switch, whose downstream ports ID.0 to ID.<N-1> are hot-plug slots.
    #[arg(long = "switch", value_name = "id=ID,bus=PORT,ports=N", value_parser = switch)]
    switches: Vec<Placed>,
    /// A device served over vfio-user, with one socket per SR-IOV VF.
    #[arg(
        long = "vfio-user",
        value_name = "socket=PATH[,bus=PORT][,vfs=PATH:...]",
        value_parser = vfio_user
    )]
    vfio_user: Vec<Placed>,
}

impl Devices {
    /// The trees the flags describe: the devices without `bus=`, with
    /// everything below them.
    pub fn assemble(self) -> Result<Vec<Device>> {
        let mut below = BTreeMap::new();
        let mut roots = Vec::new();
        let all = self.root_ports.into_iter().chain(self.switches);
        for Placed { bus, device } in all.chain(self.vfio_user) {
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

fn fill(device: Device, below: &mut BTreeMap<String, Device>) -> Device {
    let mut take = |port: &str| below.remove(port).map(|d| fill(d, below));
    match device {
        Device::RootPort(mut rp) => {
            rp.device = take(&rp.id).map(Box::new);
            Device::RootPort(rp)
        }
        Device::Switch(mut s) => {
            for (n, slot) in s.ports.iter_mut().enumerate() {
                *slot = take(&format!("{}.{n}", s.id));
            }
            Device::Switch(s)
        }
        d => d,
    }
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
    let mut o = options(s, &["id"])?;
    let device = Device::RootPort(RootPort {
        id: required(&mut o, "id")?,
        device: None,
    });
    Ok(Placed { bus: None, device })
}

fn switch(s: &str) -> Result<Placed> {
    let mut o = options(s, &["id", "bus", "ports"])?;
    let ports: usize = required(&mut o, "ports")?.parse().context("ports=")?;
    let device = Device::Switch(Switch {
        id: required(&mut o, "id")?,
        ports: vec![None; ports],
    });
    let bus = o.remove("bus").map(String::from);
    Ok(Placed { bus, device })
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
    let bus = o.remove("bus").map(String::from);
    Ok(Placed { bus, device })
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
    fn json_round_trips() {
        let vm: Vm = serde_json::from_str(
            r#"{
                "kernel": "vmlinuz",
                "memory": "1G",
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
            (Size(1 << 30), NonZeroU8::MIN, "console=hvc0")
        );
        let text = serde_json::to_string(&vm).unwrap();
        assert!(text.contains(r#""memory":"1G""#));
        assert_eq!(serde_json::from_str::<Vm>(&text).unwrap(), vm);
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
