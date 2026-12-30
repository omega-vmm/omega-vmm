//! The VM as JSON, which `omega-vmm --config` reads and `GET /v1/vm` gives.

use crate::{Cpus, Device, MemoryHotplug, Node, Size};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::num::NonZeroU8;
use std::path::{Path, PathBuf};

pub const DEFAULT_CMDLINE: &str = "console=ttyS0";
pub const DEFAULT_MEMORY: Size = Size(512 << 20);
pub const DEFAULT_CPUS: Cpus = Cpus::cores(NonZeroU8::MIN);

/// A VM: what it boots, its CPUs and memory, and its devices.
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
    /// How much more the guest can be given while it runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_hotplug: Option<MemoryHotplug>,
    /// Whether other processes can map the memory, which plugging in a
    /// device that does takes; it is so anyway if `pci` has one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shared_memory: bool,
    #[serde(default = "default_cpus")]
    pub cpus: Cpus,
    /// Whether the guest can run KVM guests of its own; if not given, an
    /// x86-64 guest can where the host allows it, and an arm64 guest cannot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nested: Option<bool>,
    /// The NUMA nodes, node n at index n; none is one node with every CPU
    /// and all memory.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub numa: Vec<Node>,
    /// The IOMMU behind the root ports with `iommu`.
    #[serde(default, skip_serializing_if = "Iommu::is_default")]
    pub iommu: Iommu,
    /// Bus 0, after the host bridge, and the virtio console and virtio-mem, if
    /// any.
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
        let text = std::fs::read_to_string(path).with_context(|| path.display().to_string())?;
        serde_json::from_str(&text).with_context(|| path.display().to_string())
    }

    /// Refuses a VM whose parts do not agree, whatever is to run it.
    pub fn validate(&self) -> Result<()> {
        let nodes = self.numa.len().max(1);
        for d in &self.pci {
            if let Device::RootPort(rp) = d {
                let (id, node) = (&rp.id, rp.numa);
                ensure!(
                    usize::from(node) < nodes,
                    "root port {id}: no NUMA node {node}"
                );
            }
        }
        let total: u64 = self.numa.iter().map(|n| n.memory.0).sum();
        ensure!(
            self.numa.is_empty() || total == self.memory.0,
            "the NUMA nodes have {total} bytes of memory, the VM {}",
            self.memory
        );
        if let Some(hotplug) = &self.memory_hotplug {
            hotplug.validate(self)?;
        }
        Ok(())
    }
}

/// The IOMMU that translates DMA from below the root ports with `iommu`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum Iommu {
    /// A virtio-iommu on bus 0.
    #[default]
    Virtio,
    /// An Intel VT-d DMA remapping hardware unit, for x86-64 guests.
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
