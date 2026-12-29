//! NVM Express 2.0 constants a host driver uses.

#![deny(missing_docs)]

/// Admin Command Set opcodes.
#[expect(
    missing_docs,
    reason = "the rest are named as the specification names them"
)]
pub mod admin {
    /// Delete I/O Submission Queue.
    pub const DELETE_SQ: u8 = 0x00;
    /// Create I/O Submission Queue.
    pub const CREATE_SQ: u8 = 0x01;
    pub const GET_LOG_PAGE: u8 = 0x02;
    /// Delete I/O Completion Queue.
    pub const DELETE_CQ: u8 = 0x04;
    /// Create I/O Completion Queue.
    pub const CREATE_CQ: u8 = 0x05;
    pub const IDENTIFY: u8 = 0x06;
    pub const SET_FEATURES: u8 = 0x09;
    pub const GET_FEATURES: u8 = 0x0a;
    /// Asynchronous Event Request.
    pub const ASYNC_EVENT: u8 = 0x0c;
    /// Virtualization Management.
    pub const VIRT_MGMT: u8 = 0x1c;
}

/// NVM Command Set opcodes.
#[expect(missing_docs, reason = "each is named as the specification names them")]
pub mod io {
    pub const FLUSH: u8 = 0x00;
    pub const WRITE: u8 = 0x01;
    pub const READ: u8 = 0x02;
}

/// Identify's Controller or Namespace Structure, CDW10 bits 7:0.
pub mod cns {
    /// Identify Namespace data structure.
    pub const NAMESPACE: u32 = 0x00;
    /// Identify Controller data structure.
    pub const CONTROLLER: u32 = 0x01;
    /// Active Namespace ID list.
    pub const ACTIVE_NAMESPACES: u32 = 0x02;
    /// Primary Controller Capabilities data structure.
    pub const PRIMARY_CAPS: u32 = 0x14;
    /// Secondary Controller list.
    pub const SECONDARY_LIST: u32 = 0x15;
}

/// Virtualization Management: its actions, CDW10 bits 3:0, and the
/// resource types they assign, bits 10:8.
pub mod virt {
    /// Secondary Controller Offline.
    pub const OFFLINE: u32 = 0x7;
    /// Secondary Controller Assign.
    pub const ASSIGN: u32 = 0x8;
    /// Secondary Controller Online.
    pub const ONLINE: u32 = 0x9;
    /// VQ Resources: queues.
    pub const VQ: u32 = 0;
    /// VI Resources: interrupt vectors.
    pub const VI: u32 = 1;
}

/// A completion's status: Status Code Type in bits 10:8, Status Code in 7:0.
pub mod status {
    /// Successful Completion.
    pub const SUCCESS: u16 = 0x000;
    /// Invalid Command Opcode.
    pub const INVALID_OPCODE: u16 = 0x001;
    /// Invalid Field in Command.
    pub const INVALID_FIELD: u16 = 0x002;
    /// Data Transfer Error.
    pub const DATA_TRANSFER: u16 = 0x004;
    /// Invalid Namespace or Format.
    pub const INVALID_NS: u16 = 0x00b;
    /// LBA Out of Range.
    pub const LBA_RANGE: u16 = 0x080;
    /// Completion Queue Invalid.
    pub const INVALID_CQ: u16 = 0x100;
    /// Invalid Queue Identifier.
    pub const INVALID_QID: u16 = 0x101;
    /// Invalid Queue Size.
    pub const INVALID_QSIZE: u16 = 0x102;
    /// Invalid Interrupt Vector.
    pub const INVALID_VECTOR: u16 = 0x108;
    /// Invalid Log Page.
    pub const INVALID_LOG_PAGE: u16 = 0x109;
    /// Invalid Queue Deletion.
    pub const QUEUE_DELETION: u16 = 0x10c;
    /// Invalid Controller Identifier.
    pub const INVALID_CTRL_ID: u16 = 0x11f;
    /// Invalid Secondary Controller State.
    pub const INVALID_SEC_STATE: u16 = 0x120;
    /// Invalid Number of Controller Resources.
    pub const INVALID_NUM_RES: u16 = 0x121;
    /// Invalid Resource Identifier.
    pub const INVALID_RES_ID: u16 = 0x122;
}
