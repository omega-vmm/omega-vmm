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

/// Correctable Error Status: Advisory Non-Fatal Error, which stands for an
/// uncorrectable [`Error`].
pub const ADVISORY_NON_FATAL: u32 = 1 << 13;

/// The severity of an error, which each Error Message is for (PCI
/// Express Base 6.2.2).
#[expect(missing_docs, reason = "each is the severity the specification names")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    Correctable,
    NonFatal,
    Fatal,
}

/// What is added to the bit of an uncorrectable [`Error`].
const UNCORRECTABLE: isize = 32;

/// An error a port can detect: its bit in Correctable Error Status, or in
/// Uncorrectable Error Status (PCI Express Base 7.8.4.5, 7.8.4.2). Written as its name in lower case, with
/// hyphens: `bad-tlp`.
#[expect(missing_docs, reason = "each is the error the specification names")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    ReceiverError = 0,
    BadTlp = 6,
    BadDllp = 7,
    ReplayNumRollover = 8,
    ReplayTimerTimeout = 12,
    CorrectedInternalError = 14,
    DataLinkProtocolError = UNCORRECTABLE + 4,
    SurpriseDownError = UNCORRECTABLE + 5,
    PoisonedTlpReceived = UNCORRECTABLE + 12,
    FlowControlProtocolError = UNCORRECTABLE + 13,
    CompletionTimeout = UNCORRECTABLE + 14,
    CompleterAbort = UNCORRECTABLE + 15,
    UnexpectedCompletion = UNCORRECTABLE + 16,
    ReceiverOverflow = UNCORRECTABLE + 17,
    MalformedTlp = UNCORRECTABLE + 18,
    UnsupportedRequestError = UNCORRECTABLE + 20,
    AcsViolation = UNCORRECTABLE + 21,
    UncorrectableInternalError = UNCORRECTABLE + 22,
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

    /// Whether it is of Correctable Error Status.
    pub const fn correctable(self) -> bool {
        (self as isize) < UNCORRECTABLE
    }

    /// Its bit in its status register, and in that one's Mask and Severity.
    pub const fn bit(self) -> u32 {
        1 << (self as isize % UNCORRECTABLE)
    }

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
