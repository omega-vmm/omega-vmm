//! Advanced Error Reporting in a port: the errors it detects, the Error
//! Messages it sends and forwards toward the Root Complex, and in a root
//! port the Root Error Status where they end.

use super::Bdf;
use super::config_space::{ConfigSpace, PortType};
use pci_spec::aer::{cor, uncor};
use pci_spec::{
    self as spec, BRIDGE_CONTROL, BRIDGE_SERR, CMD_SERR, COMMAND, SECONDARY_STATUS,
    STATUS_SIGNALED_TARGET_ABORT, STATUS_SYSTEM_ERROR, aer, pcie,
};
use vmm_api::config::PortError;

/// An `ERR_COR`, `ERR_NONFATAL` or `ERR_FATAL` Message, from the function
/// at `source`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ErrorMessage {
    pub severity: Severity,
    pub source: Bdf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    Correctable,
    NonFatal,
    Fatal,
}

/// Every uncorrectable error of `PortError`.
const UNCORRECTABLE: u32 = uncor::DATA_LINK_PROTOCOL_ERROR
    | uncor::SURPRISE_DOWN_ERROR
    | uncor::POISONED_TLP_RECEIVED
    | uncor::FLOW_CONTROL_PROTOCOL_ERROR
    | uncor::COMPLETION_TIMEOUT
    | uncor::COMPLETER_ABORT
    | uncor::UNEXPECTED_COMPLETION
    | uncor::RECEIVER_OVERFLOW
    | uncor::MALFORMED_TLP
    | uncor::UNSUPPORTED_REQUEST_ERROR
    | uncor::ACS_VIOLATION
    | uncor::UNCORRECTABLE_INTERNAL_ERROR;
/// The specification's default severity: these are fatal.
const FATAL: u32 = uncor::DATA_LINK_PROTOCOL_ERROR
    | uncor::SURPRISE_DOWN_ERROR
    | uncor::FLOW_CONTROL_PROTOCOL_ERROR
    | uncor::RECEIVER_OVERFLOW
    | uncor::MALFORMED_TLP
    | uncor::UNCORRECTABLE_INTERNAL_ERROR;
/// Every correctable error of `PortError`, and Advisory Non-Fatal.
const CORRECTABLE: u32 = cor::RECEIVER_ERROR
    | cor::BAD_TLP
    | cor::BAD_DLLP
    | cor::REPLAY_NUM_ROLLOVER
    | cor::REPLAY_TIMER_TIMEOUT
    | cor::ADVISORY_NON_FATAL_ERROR
    | cor::CORRECTED_INTERNAL_ERROR;

/// Which status register `error` sets, and its bit there.
const fn status(error: PortError) -> (bool, u32) {
    use PortError as E;
    match error {
        E::ReceiverError => (true, cor::RECEIVER_ERROR),
        E::BadTlp => (true, cor::BAD_TLP),
        E::BadDllp => (true, cor::BAD_DLLP),
        E::ReplayNumRollover => (true, cor::REPLAY_NUM_ROLLOVER),
        E::ReplayTimerTimeout => (true, cor::REPLAY_TIMER_TIMEOUT),
        E::CorrectedInternalError => (true, cor::CORRECTED_INTERNAL_ERROR),
        E::DataLinkProtocolError => (false, uncor::DATA_LINK_PROTOCOL_ERROR),
        E::SurpriseDownError => (false, uncor::SURPRISE_DOWN_ERROR),
        E::PoisonedTlpReceived => (false, uncor::POISONED_TLP_RECEIVED),
        E::FlowControlProtocolError => (false, uncor::FLOW_CONTROL_PROTOCOL_ERROR),
        E::CompletionTimeout => (false, uncor::COMPLETION_TIMEOUT),
        E::CompleterAbort => (false, uncor::COMPLETER_ABORT),
        E::UnexpectedCompletion => (false, uncor::UNEXPECTED_COMPLETION),
        E::ReceiverOverflow => (false, uncor::RECEIVER_OVERFLOW),
        E::MalformedTlp => (false, uncor::MALFORMED_TLP),
        E::UnsupportedRequestError => (false, uncor::UNSUPPORTED_REQUEST_ERROR),
        E::AcsViolation => (false, uncor::ACS_VIOLATION),
        E::UncorrectableInternalError => (false, uncor::UNCORRECTABLE_INTERNAL_ERROR),
    }
}

/// A port's Advanced Error Reporting Capability, and the Error Messages it
/// has yet to send.
#[derive(Debug)]
pub(super) struct Aer {
    cap: u16,
    pcie: u16,
    root: bool,
    /// The uncorrectable errors it detects.
    uncorrectable: u32,
    unsent: Vec<Severity>,
    /// Whether a root port has sent an MSI for errors received that
    /// software has yet to clear.
    asserted: bool,
}

impl Aer {
    /// Adds the capability to `cfg`, whose PCI Express Capability is at
    /// `pcie`. Only a downstream port detects Surprise Down and ACS
    /// violations; only a root port has the root registers.
    pub(super) fn new(cfg: &mut ConfigSpace, pcie: u16, kind: PortType) -> Self {
        let root = kind == PortType::RootPort;
        let downstream = matches!(kind, PortType::RootPort | PortType::Downstream);
        let mut uncorrectable = UNCORRECTABLE;
        if !downstream {
            uncorrectable &= !(uncor::SURPRISE_DOWN_ERROR | uncor::ACS_VIOLATION);
        }
        let len = if root { aer::ROOT_LEN } else { aer::LEN };
        let cap = cfg.ext_cap(spec::EXT_CAP_AER, 1, len);
        cfg.w1c(cap + aer::UNCOR_STATUS, uncorrectable);
        cfg.reg(
            cap + aer::UNCOR_MASK,
            uncor::UNCORRECTABLE_INTERNAL_ERROR,
            uncorrectable,
        );
        cfg.reg(
            cap + aer::UNCOR_SEVERITY,
            FATAL & uncorrectable,
            uncorrectable,
        );
        cfg.w1c(cap + aer::COR_STATUS, CORRECTABLE);
        let masked = cor::CORRECTED_INTERNAL_ERROR | cor::ADVISORY_NON_FATAL_ERROR;
        cfg.reg(cap + aer::COR_MASK, masked, CORRECTABLE);
        cfg.w1c(COMMAND, STATUS_SYSTEM_ERROR);
        cfg.w1c(
            SECONDARY_STATUS,
            STATUS_SYSTEM_ERROR | STATUS_SIGNALED_TARGET_ABORT,
        );
        if root {
            cfg.reg(cap + aer::ROOT_COMMAND, 0, 0x7);
            cfg.w1c(cap + aer::ROOT_STATUS, 0x7f);
        }
        Self {
            cap,
            pcie,
            root,
            uncorrectable,
            unsent: Vec::new(),
            asserted: false,
        }
    }

    /// An ACS Violation completed with CA, if non-fatal, is an Advisory
    /// Non-Fatal Error (§6.2.4.3).
    pub(super) fn acs_violation(
        &mut self,
        cfg: &mut ConfigSpace,
        header: [u32; 4],
        completed: bool,
    ) {
        let fatal = cfg.u32(self.cap + aer::UNCOR_SEVERITY) & uncor::ACS_VIOLATION != 0;
        if fatal || !completed {
            self.detect(cfg, PortError::AcsViolation, Some(header));
            return;
        }
        let devctl = self.pcie + pcie::DEVCTL;
        cfg.update(devctl, pcie::COR_ERR << pcie::DETECTED_SHIFT, true);
        self.set(cfg, aer::COR_STATUS, cor::ADVISORY_NON_FATAL_ERROR);
        if cfg.u32(self.cap + aer::COR_MASK) & cor::ADVISORY_NON_FATAL_ERROR != 0 {
            return;
        }
        let logged = self.set(cfg, aer::UNCOR_STATUS, uncor::ACS_VIOLATION);
        if cfg.u32(self.cap + aer::UNCOR_MASK) & uncor::ACS_VIOLATION == 0 {
            self.first_error(cfg, logged, uncor::ACS_VIOLATION, Some(header));
        }
        if cfg.u32(devctl) & pcie::COR_ERR != 0 {
            self.unsent.push(Severity::Correctable);
        }
    }

    /// Logs and signals `error` as Figure 6-2 has it. False if this port
    /// cannot detect it.
    pub(super) fn detect(
        &mut self,
        cfg: &mut ConfigSpace,
        error: PortError,
        header: Option<[u32; 4]>,
    ) -> bool {
        let (correctable, bit) = status(error);
        let (status, mask, supported) = if correctable {
            (aer::COR_STATUS, aer::COR_MASK, CORRECTABLE)
        } else {
            (aer::UNCOR_STATUS, aer::UNCOR_MASK, self.uncorrectable)
        };
        if supported & bit == 0 {
            return false;
        }
        let logged = self.set(cfg, status, bit);
        let devctl = self.pcie + pcie::DEVCTL;
        if bit == uncor::UNSUPPORTED_REQUEST_ERROR {
            cfg.update(devctl, pcie::UR_DETECTED, true);
        }
        let severity = if correctable {
            Severity::Correctable
        } else if cfg.u32(self.cap + aer::UNCOR_SEVERITY) & bit == 0 {
            Severity::NonFatal
        } else {
            Severity::Fatal
        };
        let (enable, serr) = match severity {
            Severity::Correctable => (pcie::COR_ERR, false),
            Severity::NonFatal => (pcie::NONFATAL_ERR, cfg.u32(COMMAND) & CMD_SERR != 0),
            Severity::Fatal => (pcie::FATAL_ERR, cfg.u32(COMMAND) & CMD_SERR != 0),
        };
        // Device Status logs it whatever the masks say.
        cfg.update(devctl, enable << pcie::DETECTED_SHIFT, true);
        if cfg.u32(self.cap + mask) & bit != 0 {
            return true;
        }
        if !correctable {
            self.first_error(cfg, logged, bit, header);
        }
        if cfg.u32(devctl) & enable != 0 || serr {
            self.unsent.push(severity);
        }
        if serr {
            cfg.update(COMMAND, STATUS_SYSTEM_ERROR, true);
        }
        true
    }

    /// Returns the register's value before.
    fn set(&self, cfg: &mut ConfigSpace, status: u16, bit: u32) -> u32 {
        let logged = cfg.u32(self.cap + status);
        cfg.set_u32(self.cap + status, logged | bit);
        logged
    }

    /// Points the First Error Pointer at `bit` and logs `header`, unless it
    /// points at an error still `logged`.
    fn first_error(&self, cfg: &mut ConfigSpace, logged: u32, bit: u32, header: Option<[u32; 4]>) {
        let first = self.cap + aer::CAP_CTRL;
        if logged & 1 << (cfg.u32(first) & 0x1f) != 0 {
            return;
        }
        cfg.set_u32(first, bit.trailing_zeros());
        for (i, dw) in (0..).zip(header.into_iter().flatten()) {
            cfg.set_u32(self.cap + aer::HEADER_LOG + 4 * i, dw);
        }
    }

    /// Sends the messages this port, at `at`, has yet to send, and
    /// forwards those of `received` from below if enabled: upstream onto
    /// `out`, or in a root port into Root Error Status.
    pub(super) fn route(
        &mut self,
        cfg: &mut ConfigSpace,
        at: Bdf,
        mut received: Vec<ErrorMessage>,
        out: &mut Vec<ErrorMessage>,
    ) {
        if received.iter().any(|m| m.severity != Severity::Correctable) {
            cfg.update(SECONDARY_STATUS, STATUS_SYSTEM_ERROR, true);
        }
        if cfg.u32(BRIDGE_CONTROL) & BRIDGE_SERR == 0 {
            received.clear();
        }
        let own = self.unsent.drain(..).map(|severity| ErrorMessage {
            severity,
            source: at,
        });
        let mut sent: Vec<ErrorMessage> = own.collect();
        sent.append(&mut received);
        if self.root {
            for m in sent {
                self.receive(cfg, m);
            }
        } else {
            out.append(&mut sent);
        }
    }

    fn receive(&self, cfg: &mut ConfigSpace, m: ErrorMessage) {
        let (status, id) = (self.cap + aer::ROOT_STATUS, self.cap + aer::SOURCE_ID);
        let mut s = cfg.u32(status);
        let source = u32::from(m.source.id());
        let ids = cfg.u32(id);
        if m.severity == Severity::Correctable {
            if s & aer::ROOT_COR == 0 {
                s |= aer::ROOT_COR;
                cfg.set_u32(id, ids & !0xffff | source);
            } else {
                s |= aer::ROOT_MULTIPLE_COR;
            }
        } else {
            let fatal = m.severity == Severity::Fatal;
            if s & aer::ROOT_UNCOR == 0 {
                s |= aer::ROOT_UNCOR;
                if fatal {
                    s |= aer::ROOT_FIRST_FATAL;
                }
                cfg.set_u32(id, ids & 0xffff | source << 16);
            } else {
                s |= aer::ROOT_MULTIPLE_UNCOR;
            }
            s |= if fatal {
                aer::ROOT_FATAL
            } else {
                aer::ROOT_NONFATAL
            };
        }
        cfg.set_u32(status, s);
    }

    /// Whether a root port is to send an MSI: Root Error Command has come
    /// to enable one for what Root Error Status holds.
    pub(super) fn interrupt(&mut self, cfg: &ConfigSpace) -> bool {
        let command = cfg.u32(self.cap + aer::ROOT_COMMAND);
        let status = cfg.u32(self.cap + aer::ROOT_STATUS);
        let received = [aer::ROOT_COR, aer::ROOT_NONFATAL, aer::ROOT_FATAL];
        let on = self.root && (0..3).any(|i| command & 1 << i != 0 && status & received[i] != 0);
        let rose = on && !self.asserted;
        self.asserted = on;
        rose
    }

    pub(super) fn reset(&mut self) {
        self.unsent.clear();
        self.asserted = false;
    }
}
