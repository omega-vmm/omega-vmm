//! The IOMMU device (virtio 1.4, 5.13).

#![expect(
    missing_docs,
    reason = "each is the specification's `VIRTIO_IOMMU_` constant or field of that name"
)]

pub const F_INPUT_RANGE: u32 = 0;
pub const F_MAP_UNMAP: u32 = 2;
pub const F_PROBE: u32 = 4;
pub const F_MMIO: u32 = 5;
pub const F_BYPASS_CONFIG: u32 = 6;

/// struct `virtio_iommu_config`: each field's offset.
pub mod config {
    pub const PAGE_SIZE_MASK: usize = 0;
    pub const INPUT_RANGE: usize = 8;
    pub const PROBE_SIZE: usize = 32;
    pub const BYPASS: usize = 36;
    pub const LEN: usize = 40;
}

pub const T_ATTACH: u8 = 1;
pub const T_DETACH: u8 = 2;
pub const T_MAP: u8 = 3;
pub const T_UNMAP: u8 = 4;
pub const T_PROBE: u8 = 5;

pub const S_OK: u8 = 0;
pub const S_DEVERR: u8 = 3;
pub const S_INVAL: u8 = 4;
pub const S_RANGE: u8 = 5;
pub const S_NOENT: u8 = 6;
pub const S_NOMEM: u8 = 8;

/// Each request's device-readable bytes, from the 4-byte head on,
/// before the device-writable 4-byte tail; a probe's properties
/// come between them.
pub const ATTACH_LEN: usize = 20;
pub const DETACH_LEN: usize = 20;
pub const MAP_LEN: usize = 36;
pub const UNMAP_LEN: usize = 28;
pub const PROBE_LEN: usize = 72;
pub const TAIL_LEN: usize = 4;

pub const ATTACH_F_BYPASS: u32 = 1 << 0;
pub const MAP_F_READ: u32 = 1 << 0;
pub const MAP_F_WRITE: u32 = 1 << 1;
pub const MAP_F_MMIO: u32 = 1 << 2;

pub const PROBE_T_RESV_MEM: u16 = 1;
/// struct `virtio_iommu_probe_resv_mem`, its 4-byte header included.
pub const RESV_MEM_LEN: usize = 24;
pub const RESV_MEM_T_MSI: u8 = 1;
