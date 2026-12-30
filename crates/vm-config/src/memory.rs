use crate::{Iommu, Size, Vm};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

/// Why a VM with memory hot-plug has no virtio-fs device.
pub const NO_FS: &str = "with memory hot-plug there can be no virtio-fs device, \
                         whose server maps all memory at once";

/// Linux plugs memory in and out within memory blocks of this size, or on
/// an x86-64 guest that boots with 64 GiB, of up to 2 GiB.
const MEMORY_BLOCK: Size = Size(128 << 20);

/// Memory that the guest can be given while it runs, by virtio-mem.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryHotplug {
    /// The most memory the VM can have, with what it boots with.
    pub max: Size,
    /// The NUMA node that has what is plugged in.
    #[serde(default)]
    pub numa: u8,
}

impl MemoryHotplug {
    pub(crate) fn validate(&self, vm: &Vm) -> Result<()> {
        let (max, memory, node) = (self.max, vm.memory, self.numa);
        ensure!(
            max.0 > memory.0,
            "memory hot-plug up to {max}: the VM has {memory} from the start"
        );
        ensure!(
            (max.0 - memory.0).is_multiple_of(MEMORY_BLOCK.0),
            "memory hot-plug up to {max}: it must be a multiple of {MEMORY_BLOCK} \
             more than the {memory} from the start"
        );
        ensure!(
            usize::from(node) < vm.numa.len().max(1),
            "memory hot-plug: no NUMA node {node}"
        );
        ensure!(
            vm.iommu != Iommu::Intel,
            "memory hot-plug takes --iommu virtio, not intel"
        );
        ensure!(!vm.pci.iter().any(crate::Device::bypasses_iommu), NO_FS);
        Ok(())
    }
}

/// A VM's memory, as `GET /v1/vm/memory` gives it; each size is of all that
/// it has.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Memory {
    /// What it booted with, and the least it can have.
    pub boot: Size,
    pub max: Size,
    /// What the guest was last asked to have.
    pub requested: Size,
    /// What it has.
    pub size: Size,
}

/// What `PUT /v1/vm/memory` takes.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryRequest {
    pub requested: Size,
}
