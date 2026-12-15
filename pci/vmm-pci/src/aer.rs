//! Advanced Error Reporting in a port: the errors it detects, the Error
//! Messages it sends and forwards toward the Root Complex, and in a root
//! port the Root Error Status where they end.

use super::Bdf;
use super::config_space::{ConfigSpace, PortType};
use pci_spec::{
    self as spec, BRIDGE_CONTROL, BRIDGE_SERR, CMD_SERR, COMMAND, SECONDARY_STATUS,
    STATUS_SYSTEM_ERROR, aer, pcie,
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

const SURPRISE_DOWN: u32 = 1 << 5;
const UNSUPPORTED_REQUEST: u32 = 1 << 20;
const ACS_VIOLATION: u32 = 1 << 21;
const UNCORRECTABLE_INTERNAL: u32 = 1 << 22;
/// Every uncorrectable error of `PortError`.
const UNCORRECTABLE: u32 = 0x0077_f030;
/// The specification's: Data Link Protocol, Surprise Down, Flow Control
/// Protocol, Receiver Overflow, Malformed TLP and Uncorrectable Internal
/// errors are fatal.
const FATAL: u32 = 0x0046_2030;
const CORRECTED_INTERNAL: u32 = 1 << 14;
/// Every correctable error of `PortError`.
const CORRECTABLE: u32 = 0x51c1;

/// Which status register `error` sets, and its bit there.
const fn status(error: PortError) -> (bool, u32) {
    use PortError as E;
    let (correctable, bit) = match error {
        E::ReceiverError => (true, 0),
        E::BadTlp => (true, 6),
        E::BadDllp => (true, 7),
        E::ReplayNumRollover => (true, 8),
        E::ReplayTimerTimeout => (true, 12),
        E::CorrectedInternalError => (true, 14),
        E::DataLinkProtocolError => (false, 4),
        E::SurpriseDownError => (false, 5),
        E::PoisonedTlpReceived => (false, 12),
        E::FlowControlProtocolError => (false, 13),
        E::CompletionTimeout => (false, 14),
        E::CompleterAbort => (false, 15),
        E::UnexpectedCompletion => (false, 16),
        E::ReceiverOverflow => (false, 17),
        E::MalformedTlp => (false, 18),
        E::UnsupportedRequestError => (false, 20),
        E::AcsViolation => (false, 21),
        E::UncorrectableInternalError => (false, 22),
    };
    (correctable, 1 << bit)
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
            uncorrectable &= !(SURPRISE_DOWN | ACS_VIOLATION);
        }
        let len = if root { aer::ROOT_LEN } else { aer::LEN };
        let cap = cfg.ext_cap(spec::EXT_CAP_AER, 1, len);
        cfg.w1c(cap + aer::UNCOR_STATUS, uncorrectable);
        cfg.reg(cap + aer::UNCOR_MASK, UNCORRECTABLE_INTERNAL, uncorrectable);
        cfg.reg(
            cap + aer::UNCOR_SEVERITY,
            FATAL & uncorrectable,
            uncorrectable,
        );
        cfg.w1c(cap + aer::COR_STATUS, CORRECTABLE);
        cfg.reg(cap + aer::COR_MASK, CORRECTED_INTERNAL, CORRECTABLE);
        cfg.w1c(COMMAND, STATUS_SYSTEM_ERROR);
        cfg.w1c(SECONDARY_STATUS, STATUS_SYSTEM_ERROR);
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

    /// Logs `error`, and unless masked or disabled, sends a message of
    /// its severity. False if this port cannot detect it.
    pub(super) fn detect(&mut self, cfg: &mut ConfigSpace, error: PortError) -> bool {
        let (correctable, bit) = status(error);
        let (status, mask, supported) = if correctable {
            (aer::COR_STATUS, aer::COR_MASK, CORRECTABLE)
        } else {
            (aer::UNCOR_STATUS, aer::UNCOR_MASK, self.uncorrectable)
        };
        if supported & bit == 0 {
            return false;
        }
        let logged = cfg.u32(self.cap + status);
        cfg.set_u32(self.cap + status, logged | bit);
        let devctl = self.pcie + pcie::DEVCTL;
        if bit == UNSUPPORTED_REQUEST {
            cfg.update(devctl, pcie::UR_DETECTED, true);
        }
        if cfg.u32(self.cap + mask) & bit != 0 {
            return true;
        }
        let severity = if correctable {
            Severity::Correctable
        } else {
            let first = self.cap + aer::CAP_CTRL;
            if logged & 1 << (cfg.u32(first) & 0x1f) == 0 {
                cfg.set_u32(first, bit.trailing_zeros());
            }
            if cfg.u32(self.cap + aer::UNCOR_SEVERITY) & bit == 0 {
                Severity::NonFatal
            } else {
                Severity::Fatal
            }
        };
        let (enable, serr) = match severity {
            Severity::Correctable => (pcie::COR_ERR, false),
            Severity::NonFatal => (pcie::NONFATAL_ERR, cfg.u32(COMMAND) & CMD_SERR != 0),
            Severity::Fatal => (pcie::FATAL_ERR, cfg.u32(COMMAND) & CMD_SERR != 0),
        };
        cfg.update(devctl, enable << pcie::DETECTED_SHIFT, true);
        if cfg.u32(devctl) & enable != 0 || serr {
            self.unsent.push(severity);
        }
        if serr {
            cfg.update(COMMAND, STATUS_SYSTEM_ERROR, true);
        }
        true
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
