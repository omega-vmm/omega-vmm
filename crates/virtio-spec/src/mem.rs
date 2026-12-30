//! The memory device (virtio 1.4, 5.15).

#![expect(
    missing_docs,
    reason = "each is the specification's `VIRTIO_MEM_` constant or field of that name"
)]

pub const F_ACPI_PXM: u32 = 0;
pub const F_UNPLUGGED_INACCESSIBLE: u32 = 1;

/// struct `virtio_mem_config`: each field's offset.
pub mod config {
    pub const BLOCK_SIZE: usize = 0;
    pub const NODE_ID: usize = 8;
    pub const ADDR: usize = 16;
    pub const REGION_SIZE: usize = 24;
    pub const USABLE_REGION_SIZE: usize = 32;
    pub const PLUGGED_SIZE: usize = 40;
    pub const REQUESTED_SIZE: usize = 48;
    pub const LEN: usize = 56;
}

pub const REQ_PLUG: u16 = 0;
pub const REQ_UNPLUG: u16 = 1;
pub const REQ_UNPLUG_ALL: u16 = 2;
pub const REQ_STATE: u16 = 3;

/// struct `virtio_mem_req`, device-readable: its type, and at these offsets
/// the first block's address and how many blocks.
pub const REQ_LEN: usize = 24;
pub const REQ_ADDR: usize = 8;
pub const REQ_NB_BLOCKS: usize = 16;

pub const RESP_ACK: u16 = 0;
pub const RESP_NACK: u16 = 1;
pub const RESP_BUSY: u16 = 2;
pub const RESP_ERROR: u16 = 3;

/// struct `virtio_mem_resp`, device-writable: its type, and at this offset
/// the state asked for.
pub const RESP_LEN: usize = 10;
pub const RESP_STATE: usize = 8;

pub const STATE_PLUGGED: u16 = 0;
pub const STATE_UNPLUGGED: u16 = 1;
pub const STATE_MIXED: u16 = 2;
