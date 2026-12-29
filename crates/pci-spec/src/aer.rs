//! The Advanced Error Reporting Extended Capability.

use std::fmt;
use std::str::FromStr;

/// Uncorrectable Error Status.
pub const UNCOR_STATUS: u16 = 0x04;
/// Uncorrectable Error Mask.
pub const UNCOR_MASK: u16 = 0x08;
/// Uncorrectable Error Severity.
pub const UNCOR_SEVERITY: u16 = 0x0c;
/// Correctable Error Status.
pub const COR_STATUS: u16 = 0x10;
/// Correctable Error Mask.
pub const COR_MASK: u16 = 0x14;
/// Advanced Error Capabilities and Control: the First Error Pointer.
pub const CAP_CTRL: u16 = 0x18;
/// The header of the TLP of the error the First Error Pointer points
/// to, 4 DWs.
pub const HEADER_LOG: u16 = 0x1c;
/// Root Error Command.
pub const ROOT_COMMAND: u16 = 0x2c;
/// Root Error Status.
pub const ROOT_STATUS: u16 = 0x30;
/// The first `ERR_COR`'s Requester ID, and in the upper half the first
/// `ERR_FATAL`'s or `ERR_NONFATAL`'s.
pub const SOURCE_ID: u16 = 0x34;
/// The capability's length without the root port registers.
pub const LEN: u16 = 0x2c;
/// The capability's length with the root port registers.
pub const ROOT_LEN: u16 = 0x38;

/// Root Error Status: `ERR_COR` Received.
pub const ROOT_COR: u32 = 1 << 0;
/// Root Error Status: Multiple `ERR_COR` Received.
pub const ROOT_MULTIPLE_COR: u32 = 1 << 1;
/// Root Error Status: `ERR_FATAL`/`NONFATAL` Received.
pub const ROOT_UNCOR: u32 = 1 << 2;
/// Root Error Status: Multiple `ERR_FATAL`/`NONFATAL` Received.
pub const ROOT_MULTIPLE_UNCOR: u32 = 1 << 3;
/// Root Error Status: First Uncorrectable Fatal.
pub const ROOT_FIRST_FATAL: u32 = 1 << 4;
/// Root Error Status: Non-Fatal Error Messages Received.
pub const ROOT_NONFATAL: u32 = 1 << 5;
/// Root Error Status: Fatal Error Messages Received.
pub const ROOT_FATAL: u32 = 1 << 6;

/// The bits of Uncorrectable Error Status, and of its Mask and
/// Severity (PCI Express Base 7.8.4.2).
#[expect(missing_docs, reason = "each is the error the specification names")]
pub mod uncor {
    pub const DATA_LINK_PROTOCOL_ERROR: u32 = 1 << 4;
    pub const SURPRISE_DOWN_ERROR: u32 = 1 << 5;
    pub const POISONED_TLP_RECEIVED: u32 = 1 << 12;
    pub const FLOW_CONTROL_PROTOCOL_ERROR: u32 = 1 << 13;
    pub const COMPLETION_TIMEOUT: u32 = 1 << 14;
    pub const COMPLETER_ABORT: u32 = 1 << 15;
    pub const UNEXPECTED_COMPLETION: u32 = 1 << 16;
    pub const RECEIVER_OVERFLOW: u32 = 1 << 17;
    pub const MALFORMED_TLP: u32 = 1 << 18;
    pub const ECRC_ERROR: u32 = 1 << 19;
    pub const UNSUPPORTED_REQUEST_ERROR: u32 = 1 << 20;
    pub const ACS_VIOLATION: u32 = 1 << 21;
    pub const UNCORRECTABLE_INTERNAL_ERROR: u32 = 1 << 22;
    pub const MC_BLOCKED_TLP: u32 = 1 << 23;
    pub const ATOMICOP_EGRESS_BLOCKED: u32 = 1 << 24;
    pub const TLP_PREFIX_BLOCKED_ERROR: u32 = 1 << 25;
}

/// The bits of Correctable Error Status, and of its Mask (PCI Express
/// Base 7.8.4.5).
#[expect(missing_docs, reason = "each is the error the specification names")]
pub mod cor {
    pub const RECEIVER_ERROR: u32 = 1 << 0;
    pub const BAD_TLP: u32 = 1 << 6;
    pub const BAD_DLLP: u32 = 1 << 7;
    pub const REPLAY_NUM_ROLLOVER: u32 = 1 << 8;
    pub const REPLAY_TIMER_TIMEOUT: u32 = 1 << 12;
    pub const ADVISORY_NON_FATAL_ERROR: u32 = 1 << 13;
    pub const CORRECTED_INTERNAL_ERROR: u32 = 1 << 14;
    pub const HEADER_LOG_OVERFLOW: u32 = 1 << 15;
}

/// The severity of an error, which each Error Message is for (PCI
/// Express Base 6.2.2).
#[expect(missing_docs, reason = "each is the severity the specification names")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    Correctable,
    NonFatal,
    Fatal,
}

/// An error a port can detect: one of the bits of Correctable or
/// Uncorrectable Error Status. Written as its name in lower case, with
/// hyphens: `bad-tlp`.
#[expect(missing_docs, reason = "each is the error the specification names")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    ReceiverError,
    BadTlp,
    BadDllp,
    ReplayNumRollover,
    ReplayTimerTimeout,
    CorrectedInternalError,
    DataLinkProtocolError,
    SurpriseDownError,
    PoisonedTlpReceived,
    FlowControlProtocolError,
    CompletionTimeout,
    CompleterAbort,
    UnexpectedCompletion,
    ReceiverOverflow,
    MalformedTlp,
    UnsupportedRequestError,
    AcsViolation,
    UncorrectableInternalError,
}

impl Error {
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

    /// As it is written.
    pub const fn name(self) -> &'static str {
        match self {
            Self::ReceiverError => "receiver-error",
            Self::BadTlp => "bad-tlp",
            Self::BadDllp => "bad-dllp",
            Self::ReplayNumRollover => "replay-num-rollover",
            Self::ReplayTimerTimeout => "replay-timer-timeout",
            Self::CorrectedInternalError => "corrected-internal-error",
            Self::DataLinkProtocolError => "data-link-protocol-error",
            Self::SurpriseDownError => "surprise-down-error",
            Self::PoisonedTlpReceived => "poisoned-tlp-received",
            Self::FlowControlProtocolError => "flow-control-protocol-error",
            Self::CompletionTimeout => "completion-timeout",
            Self::CompleterAbort => "completer-abort",
            Self::UnexpectedCompletion => "unexpected-completion",
            Self::ReceiverOverflow => "receiver-overflow",
            Self::MalformedTlp => "malformed-tlp",
            Self::UnsupportedRequestError => "unsupported-request-error",
            Self::AcsViolation => "acs-violation",
            Self::UncorrectableInternalError => "uncorrectable-internal-error",
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl FromStr for Error {
    type Err = UnknownError;

    fn from_str(s: &str) -> Result<Self, UnknownError> {
        let mut all = Self::ALL.into_iter();
        all.find(|e| e.name() == s).ok_or(UnknownError)
    }
}

/// A name that no [`Error`] has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnknownError;

impl fmt::Display for UnknownError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("no error a port detects")
    }
}

impl std::error::Error for UnknownError {}
