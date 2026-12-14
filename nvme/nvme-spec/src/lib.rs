//! NVM Express 2.0 constants a host driver uses.

pub mod admin {
    pub const DELETE_SQ: u8 = 0x00;
    pub const CREATE_SQ: u8 = 0x01;
    pub const GET_LOG_PAGE: u8 = 0x02;
    pub const DELETE_CQ: u8 = 0x04;
    pub const CREATE_CQ: u8 = 0x05;
    pub const IDENTIFY: u8 = 0x06;
    pub const SET_FEATURES: u8 = 0x09;
    pub const GET_FEATURES: u8 = 0x0a;
    pub const ASYNC_EVENT: u8 = 0x0c;
    pub const VIRT_MGMT: u8 = 0x1c;
}

pub mod io {
    pub const FLUSH: u8 = 0x00;
    pub const WRITE: u8 = 0x01;
    pub const READ: u8 = 0x02;
}

/// Identify's Controller or Namespace Structure, CDW10 bits 7:0.
pub mod cns {
    pub const NAMESPACE: u32 = 0x00;
    pub const CONTROLLER: u32 = 0x01;
    pub const ACTIVE_NAMESPACES: u32 = 0x02;
    pub const PRIMARY_CAPS: u32 = 0x14;
    pub const SECONDARY_LIST: u32 = 0x15;
}

/// Virtualization Management: its actions, CDW10 bits 3:0, and the
/// resource types they assign, bits 10:8.
pub mod virt {
    pub const OFFLINE: u32 = 0x7;
    pub const ASSIGN: u32 = 0x8;
    pub const ONLINE: u32 = 0x9;
    pub const VQ: u32 = 0;
    pub const VI: u32 = 1;
}

/// A completion's status: Status Code Type in bits 10:8, Status Code in 7:0.
pub mod status {
    pub const SUCCESS: u16 = 0x000;
    pub const INVALID_OPCODE: u16 = 0x001;
    pub const INVALID_FIELD: u16 = 0x002;
    pub const DATA_TRANSFER: u16 = 0x004;
    pub const INVALID_NS: u16 = 0x00b;
    pub const LBA_RANGE: u16 = 0x080;
    pub const INVALID_CQ: u16 = 0x100;
    pub const INVALID_QID: u16 = 0x101;
    pub const INVALID_QSIZE: u16 = 0x102;
    pub const INVALID_VECTOR: u16 = 0x108;
    pub const INVALID_LOG_PAGE: u16 = 0x109;
    pub const QUEUE_DELETION: u16 = 0x10c;
    pub const INVALID_CTRL_ID: u16 = 0x11f;
    pub const INVALID_SEC_STATE: u16 = 0x120;
    pub const INVALID_NUM_RES: u16 = 0x121;
    pub const INVALID_RES_ID: u16 = 0x122;
}
