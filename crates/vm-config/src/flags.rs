//! The flags of `omega-vmm` and `omega-remote` that describe devices, NUMA
//! nodes and memory hot-plug.

use crate::{
    Device, Disk, Fs, MemoryHotplug, Net, Node, PcieLink, Rng, RootPort, Switch, Vfio, VfioUser,
    Vsock,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use std::collections::BTreeMap;
use std::num::{NonZeroU8, ParseIntError};
use std::path::PathBuf;
use std::str::FromStr;

/// `--numa cpus=0-3,memory=1G[,distances=10:20]`.
pub fn numa_node(s: &str) -> Result<Node> {
    let mut o = options(s, &["cpus", "memory", "distances"])?;
    let distances = o.remove("distances").map_or(Ok(Vec::new()), |d| {
        d.split(':')
            .map(|n| {
                let distance = n.parse();
                distance.map_err(|e| anyhow!("distance {n:?}: {e}"))
            })
            .collect()
    })?;
    Ok(Node {
        cpus: o.remove("cpus").unwrap_or_default().parse()?,
        memory: required(&mut o, "memory")?.parse()?,
        distances,
    })
}

/// `--memory-hotplug max=8G[,numa=1]`.
pub fn memory_hotplug(s: &str) -> Result<MemoryHotplug> {
    let mut o = options(s, &["max", "numa"])?;
    Ok(MemoryHotplug {
        max: required(&mut o, "max")?.parse()?,
        numa: number(&mut o, "numa")?.unwrap_or(0),
    })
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
    /// A device served over vfio-user, with one socket per SR-IOV VF. Linux
    /// only.
    #[arg(
        long = "vfio-user",
        value_name = "socket=PATH[,bus=PORT][,vfs=PATH:...]",
        value_parser = vfio_user
    )]
    vfio_user: Vec<Placed>,
    /// A function on this host, bound to vfio-pci, without its VFs. Linux
    /// only.
    #[arg(long = "vfio", value_name = "device=BDF[,bus=PORT]", value_parser = vfio)]
    vfio: Vec<Placed>,
    /// virtio-net on a Linux tap, where more than one queue pair needs a
    /// multi-queue tap; or on the Unix datagram socket at PATH, a frame a
    /// datagram, such as gvproxy's --listen-vfkit. That program must have
    /// made the socket already, in a directory where omega-vmm can make one
    /// of its own.
    #[arg(
        long = "net",
        value_name = "tap=NAME[,queues=N]|socket=PATH[,mac=MAC][,bus=PORT]",
        value_parser = net
    )]
    net: Vec<Placed>,
    /// virtio-blk on a file or, on Linux, a block device.
    #[arg(
        long = "disk",
        value_name = "path=PATH[,readonly=on][,direct=on][,queues=N][,serial=TEXT][,bus=PORT]",
        value_parser = disk
    )]
    disk: Vec<Placed>,
    /// virtio-fs: a directory of the host's, which the guest mounts as TAG,
    /// served over vhost-user, as by virtiofsd, on the socket at PATH. Linux
    /// only. The server can reach all of the guest's memory, so its port
    /// cannot be behind the IOMMU.
    #[arg(
        long = "fs",
        value_name = "socket=PATH,tag=TAG[,queues=N][,bus=PORT]",
        value_parser = fs
    )]
    fs: Vec<Placed>,
    /// virtio-rng: random bytes from the host.
    #[arg(
        long = "rng",
        value_name = "bus=PORT",
        num_args = 0..=1,
        default_missing_value = "",
        value_parser = rng
    )]
    rng: Vec<Placed>,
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
        .chain(self.fs)
        .chain(self.rng)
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
    for (id, slot) in device.ports_mut() {
        *slot = below.remove(&id).map(|d| Box::new(fill(d, below)));
    }
    device
}

/// `key=value,...` with only `keys`.
pub(crate) fn options<'a>(s: &'a str, keys: &[&str]) -> Result<BTreeMap<&'a str, &'a str>> {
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

/// The number that option `key` gives, if it is given.
fn number<T>(options: &mut BTreeMap<&str, &str>, key: &str) -> Result<Option<T>>
where
    T: FromStr<Err = ParseIntError>,
{
    let n = options.remove(key).map(str::parse).transpose();
    n.map_err(|e| anyhow!("{key}=: {e}"))
}

fn required(options: &mut BTreeMap<&str, &str>, key: &str) -> Result<String> {
    let value = options.remove(key).filter(|v| !v.is_empty());
    value
        .map(String::from)
        .with_context(|| format!("{key}= is required"))
}

fn root_port(s: &str) -> Result<Placed> {
    let mut o = options(s, &["id", "iommu", "numa"])?;
    let numa = number(&mut o, "numa")?.unwrap_or(0);
    let device = Device::RootPort(RootPort {
        id: required(&mut o, "id")?,
        iommu: on_off(&mut o, "iommu")?,
        numa,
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
    let ports = number(&mut o, "ports")?.context("ports= is required")?;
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
        addr: addr.parse()?,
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

fn net(s: &str) -> Result<Placed> {
    let mut o = options(s, &["tap", "socket", "mac", "queues", "bus"])?;
    let mut wire = |key| o.remove(key).filter(|v| !v.is_empty());
    let tap = wire("tap").map(String::from);
    let socket = wire("socket").map(PathBuf::from);
    let mac = o.remove("mac").map(str::parse).transpose()?;
    let queues = number(&mut o, "queues")?.unwrap_or(NonZeroU8::MIN);
    let device = Device::Net(Net::new(tap, socket, mac, queues)?);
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
        queues: number(&mut o, "queues")?,
        serial: o.remove("serial").map(str::parse).transpose()?,
    });
    Ok(Placed::new(device, &mut o))
}

fn fs(s: &str) -> Result<Placed> {
    let mut o = options(s, &["socket", "tag", "queues", "bus"])?;
    let device = Device::Fs(Fs {
        socket: required(&mut o, "socket")?.into(),
        tag: required(&mut o, "tag")?.parse()?,
        queues: number(&mut o, "queues")?.unwrap_or(NonZeroU8::MIN),
    });
    Ok(Placed::new(device, &mut o))
}

fn rng(s: &str) -> Result<Placed> {
    let mut o = if s.is_empty() {
        BTreeMap::new()
    } else {
        options(s, &["bus"])?
    };
    Ok(Placed::new(Device::Rng(Rng), &mut o))
}

fn vsock(s: &str) -> Result<Placed> {
    let mut o = options(s, &["cid", "socket", "bus"])?;
    let device = Device::Vsock(Vsock {
        cid: number(&mut o, "cid")?.context("cid= is required")?,
        socket: required(&mut o, "socket")?.into(),
    });
    Ok(Placed::new(device, &mut o))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CpuList, Mac, Size, Wire};
    use clap::Parser;

    #[derive(Parser)]
    #[command(no_binary_name = true)]
    struct Flags {
        #[command(flatten)]
        devices: Devices,
    }

    fn assemble(args: &str) -> std::result::Result<Vec<Device>, String> {
        let flags = Flags::try_parse_from(args.split_whitespace());
        flags
            .map_err(|e| e.to_string())?
            .devices
            .assemble()
            .map_err(|e| e.to_string())
    }

    fn vfio(socket: &str) -> Device {
        Device::VfioUser(VfioUser {
            socket: socket.into(),
            vfs: Vec::new(),
        })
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
            ports: vec![Some(Box::new(pf)), None],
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
        let err = |args| assemble(args).unwrap_err();
        assert_eq!(
            err("--root-port id=rp0 --vfio-user socket=a,bus=rp1"),
            "vfio-user a: no port rp1"
        );
        assert!(err("--vfio-user socket=a,bus=p --vfio-user socket=b,bus=p").contains("p has two"));
        assert!(err("--switch id=s,ports=2,port=1").contains("unknown option \"port\""));
        assert!(err("--switch id=s").contains("ports= is required"));
        assert!(err("--vfio-user bus=x").contains("socket= is required"));
        assert!(err("--disk path=d,serial=123456789012345678901").contains("up to 20 bytes"));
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
        assert_eq!(s.ports, [None, Some(Box::new(vfio("a")))]);
        let two = Flags::try_parse_from("--vfio-user socket=a --vfio-user socket=b".split(' '));
        assert!(two.unwrap().devices.subtree().is_err());
    }

    #[test]
    fn an_rng_needs_no_options() {
        let pci = assemble("--rng --root-port id=rp0 --rng bus=rp0").unwrap();
        let rng = Device::Rng(Rng);
        let rp = Device::RootPort(RootPort {
            id: "rp0".into(),
            iommu: false,
            numa: 0,
            device: Some(Box::new(rng.clone())),
        });
        assert_eq!(pci, [rp, rng]);
        assert!(assemble("--rng source=/dev/zero").is_err());
        let json = serde_json::to_string(&pci).unwrap();
        assert_eq!(serde_json::from_str::<Vec<Device>>(&json).unwrap(), pci);
        assert!(serde_json::from_str::<Device>(r#"{"type":"rng","source":"/a"}"#).is_err());
    }

    #[test]
    fn virtio_flags() {
        let pci = assemble(
            "--root-port id=rp0 --net tap=t0,mac=52:54:00:00:00:01,queues=2,bus=rp0 \
             --disk path=d.img,readonly=on,direct=on,serial=0001 --vsock cid=3,socket=v.sock",
        )
        .unwrap();
        let net = Device::Net(Net {
            wire: Wire::Tap("t0".into()),
            mac: Some(Mac([0x52, 0x54, 0, 0, 0, 1])),
            queues: NonZeroU8::new(2).unwrap(),
        });
        let disk = Device::Disk(Disk {
            path: "d.img".into(),
            readonly: true,
            direct: true,
            queues: None,
            serial: Some("0001".parse().unwrap()),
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
    fn net_on_a_socket() {
        let pci = assemble("--net socket=/run/n.sock,mac=52:54:00:00:00:01").unwrap();
        let net = Device::Net(Net {
            wire: Wire::Socket("/run/n.sock".into()),
            mac: Some(Mac([0x52, 0x54, 0, 0, 0, 1])),
            queues: NonZeroU8::MIN,
        });
        assert_eq!(pci, [net]);
        let json = serde_json::to_string(&pci).unwrap();
        assert_eq!(serde_json::from_str::<Vec<Device>>(&json).unwrap(), pci);
        for bad in [
            "tap=t,socket=s",
            "mac=52:54:00:00:00:01",
            "socket=",
            "socket=s,queues=2",
        ] {
            assert!(assemble(&format!("--net {bad}")).is_err(), "{bad}");
        }
    }

    #[test]
    fn an_fs_has_a_socket_and_a_tag() {
        let pci = assemble(
            "--root-port id=rp0 --fs socket=/run/a.sock,tag=share,queues=4,bus=rp0 \
             --fs socket=b.sock,tag=b",
        )
        .unwrap();
        let fs = |socket: &str, tag: &str, queues| {
            Device::Fs(Fs {
                socket: socket.into(),
                tag: tag.parse().unwrap(),
                queues: NonZeroU8::new(queues).unwrap(),
            })
        };
        assert_eq!(pci[1], fs("b.sock", "b", 1));
        assert_eq!(pci[0].ports()[0].1, Some(&fs("/run/a.sock", "share", 4)));
        assert!(pci.iter().all(|d| d.maps_memory() && d.bypasses_iommu()));
        let json = serde_json::to_string(&pci).unwrap();
        let share = r#"{"type":"fs","socket":"/run/a.sock","tag":"share","queues":4}"#;
        assert!(json.contains(share), "{json}");
        assert_eq!(serde_json::from_str::<Vec<Device>>(&json).unwrap(), pci);

        let longest = "t".repeat(36);
        assert!(assemble(&format!("--fs socket=s,tag={longest}")).is_ok());
        for bad in [
            &format!("socket=s,tag={longest}t"),
            "socket=s,tag=",
            "socket=s",
            "tag=t",
            "socket=s,tag=t,queues=0",
        ] {
            assert!(assemble(&format!("--fs {bad}")).is_err(), "{bad}");
        }
        for bad in ["", "a\\u0000b"] {
            let json = format!(r#"{{"type":"fs","socket":"s","tag":"{bad}"}}"#);
            let e = serde_json::from_str::<Device>(&json).unwrap_err();
            assert!(e.to_string().contains("1 to 36 bytes"), "{e}");
        }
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
}
