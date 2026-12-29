//! The ACS Extended Capability: ACS Capability, and in its upper half ACS
//! Control.

/// ACS Capability, and in its upper half ACS Control.
pub const CAP: u16 = 0x04;
/// The capability's length, without an Egress Control Vector.
pub const LEN: u16 = 0x08;

/// ACS Source Validation.
pub const SOURCE_VALIDATION: u32 = 1 << 0;
/// ACS Translation Blocking.
pub const TRANSLATION_BLOCKING: u32 = 1 << 1;
/// ACS P2P Request Redirect.
pub const P2P_REQUEST_REDIRECT: u32 = 1 << 2;
/// ACS P2P Completion Redirect.
pub const P2P_COMPLETION_REDIRECT: u32 = 1 << 3;
/// ACS Upstream Forwarding.
pub const UPSTREAM_FORWARDING: u32 = 1 << 4;
/// ACS Direct Translated P2P.
pub const DIRECT_TRANSLATED_P2P: u32 = 1 << 6;
/// What a Switch Downstream Port must implement, or a Root Port with
/// peer-to-peer traffic and ATS.
pub const PORT: u32 = SOURCE_VALIDATION
    | TRANSLATION_BLOCKING
    | P2P_REQUEST_REDIRECT
    | P2P_COMPLETION_REDIRECT
    | UPSTREAM_FORWARDING
    | DIRECT_TRANSLATED_P2P;
