//! `ESR_ELx`: why an instruction exited, and what the guest is told of an
//! exception of its own.

use std::fmt;

const CLASS: u32 = 26;
const WAIT: u64 = 0x01;
const HVC: u64 = 0x16;
const SMC: u64 = 0x17;
const SYS_REG: u64 = 0x18;
/// Of a lower exception level; of the same, one more.
const INSTRUCTION_ABORT: u64 = 0x20;
const DATA_ABORT: u64 = 0x24;

/// The instruction was of 32 bits.
const IL: u64 = 1 << 25;
/// A data abort's, `S1PTW` an instruction abort's too: the syndrome is
/// valid, the access was cache maintenance, was a page table walk's, wrote.
const ISV: u64 = 1 << 24;
const CM: u64 = 1 << 8;
const S1PTW: u64 = 1 << 7;
const WNR: u64 = 1 << 6;
/// Sign extended, and to 64 bits.
const SSE: u64 = 1 << 21;
const SF: u64 = 1 << 15;
/// The fault status of a synchronous external abort.
const EXTERNAL: u64 = 0x10;

/// Why an instruction exited.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Class {
    /// A load or store where there is no RAM.
    Access(Access),
    Abort(Abort),
    Hvc,
    Smc,
    SysReg(SysReg),
    /// WFI or WFE.
    Wait,
    /// Any other, by its class.
    Other(u64),
}

/// A load or store of one general register.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Access {
    pub write: bool,
    /// In bytes.
    pub size: usize,
    /// 31 is zero.
    pub reg: u8,
    /// A load's, if it is sign extended, and of a 64-bit register.
    signed: bool,
    wide: bool,
}

/// An access that is not the VMM's to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Abort {
    /// By an instruction whose operands the CPU does not give.
    Undecoded,
    /// By a page table walk.
    Walk,
    /// Of an instruction.
    Fetch,
    /// Of no data: there is nothing to do.
    CacheMaintenance,
}

/// An access to a system register, or a system instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SysReg {
    /// `Op0`, `Op1`, `CRn`, `CRm` and `Op2`, as an MSR has them and the
    /// framework numbers registers.
    pub id: u16,
    pub write: bool,
    /// 31 is zero.
    pub reg: u8,
}

pub(super) const fn decode(esr: u64) -> Class {
    match esr >> CLASS & 0x3f {
        WAIT => Class::Wait,
        HVC => Class::Hvc,
        SMC => Class::Smc,
        SYS_REG => Class::SysReg(SysReg {
            id: ((esr >> 20 & 3) << 14
                | (esr >> 14 & 7) << 11
                | (esr >> 10 & 0xf) << 7
                | (esr >> 1 & 0xf) << 3
                | esr >> 17 & 7) as u16,
            write: esr & 1 == 0,
            reg: (esr >> 5 & 0x1f) as u8,
        }),
        INSTRUCTION_ABORT => Class::Abort(Abort::Fetch),
        DATA_ABORT if esr & CM != 0 => Class::Abort(Abort::CacheMaintenance),
        DATA_ABORT if esr & S1PTW != 0 => Class::Abort(Abort::Walk),
        DATA_ABORT if esr & ISV == 0 => Class::Abort(Abort::Undecoded),
        DATA_ABORT => Class::Access(Access {
            write: esr & WNR != 0,
            size: 1 << (esr >> 22 & 3),
            reg: (esr >> 16 & 0x1f) as u8,
            signed: esr & SSE != 0,
            wide: esr & SF != 0,
        }),
        class => Class::Other(class),
    }
}

/// Who has a system register the framework leaves to us.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Owner {
    /// The framework, if asked: only the guest's own accesses exit.
    Framework,
    /// Nobody: it reads as zero, and writes do nothing.
    Zero,
    /// Nobody, and an access is undefined.
    Undefined,
}

/// `CNTHCTL_EL2`, which KVM in the guest reads and writes as it enters its
/// own guests.
const CNTHCTL_EL2: u16 = 0xe708;
/// `LORSA_EL1`, `LOREA_EL1`, `LORN_EL1`, `LORC_EL1` and `LORID_EL1`: the
/// limited ordering regions, of which there are none. Linux turns them off
/// as it starts.
const LOR: [u16; 5] = [0xc520, 0xc521, 0xc522, 0xc523, 0xc527];

impl SysReg {
    /// Whose it is, read or written, in a guest with EL2 or without.
    pub(super) fn owner(self, el2: bool) -> Owner {
        match self.id {
            CNTHCTL_EL2 if el2 => Owner::Framework,
            id if LOR.contains(&id) => Owner::Zero,
            _ => Owner::Undefined,
        }
    }
}

impl Access {
    /// What a load of `data` leaves in its register.
    pub(super) fn extend(&self, data: &[u8]) -> u64 {
        let negative = self.signed && data.last().is_some_and(|b| b & 0x80 != 0);
        let mut value = [if negative { 0xff } else { 0 }; 8];
        value[..data.len()].copy_from_slice(data);
        let value = u64::from_le_bytes(value);
        if self.wide {
            value
        } else {
            u64::from(value as u32)
        }
    }
}

impl fmt::Display for SysReg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let id = self.id;
        write!(
            f,
            "{} of S{}_{}_C{}_C{}_{}",
            if self.write { "write" } else { "read" },
            id >> 14,
            id >> 11 & 7,
            id >> 7 & 0xf,
            id >> 3 & 0xf,
            id & 7
        )
    }
}

/// The syndrome of a synchronous external abort of the access in `esr`.
pub(super) const fn external_abort(esr: u64) -> u64 {
    esr >> CLASS << CLASS | esr & (IL | WNR | CM) | EXTERNAL
}

/// The syndrome of an undefined instruction, in place of `esr`.
pub(super) const fn undefined(esr: u64) -> u64 {
    esr & IL
}

/// `esr` as the exception level that takes it has it: an abort's class says
/// if it is from the `same`.
pub(super) const fn from_level(esr: u64, same: bool) -> u64 {
    match esr >> CLASS {
        INSTRUCTION_ABORT | DATA_ABORT if same => esr | 1 << CLASS,
        _ => esr,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `esr` as a load or store, and what it is.
    fn access(esr: u64) -> Access {
        let class = decode(DATA_ABORT << CLASS | IL | ISV | esr);
        let Class::Access(access) = class else {
            panic!("{class:?}");
        };
        access
    }

    #[test]
    fn loads_and_stores() {
        // str w3, then ldrsh x4 and ldrsb w5, then ldr xzr.
        let store = access(2 << 22 | 3 << 16 | WNR);
        assert_eq!((store.write, store.size, store.reg), (true, 4, 3));
        let load = access(1 << 22 | SSE | 4 << 16 | SF);
        assert_eq!((load.write, load.size, load.reg), (false, 2, 4));
        assert_eq!(load.extend(&[0, 0x80]), 0xffff_ffff_ffff_8000);
        assert_eq!(load.extend(&[0xff, 0x7f]), 0x7fff);
        let load = access(SSE | 5 << 16);
        assert_eq!(load.extend(&[0x80]), 0xffff_ff80);
        let load = access(3 << 22 | 31 << 16 | SF);
        assert_eq!((load.size, load.reg), (8, 31));
        assert_eq!(load.extend(&[0xff; 8]), !0);
        assert_eq!(access(2 << 22).extend(&[0xff; 4]), 0xffff_ffff);
    }

    #[test]
    fn aborts_that_are_no_access() {
        let data = DATA_ABORT << CLASS;
        let abort = |esr| decode(esr);
        assert_eq!(abort(data), Class::Abort(Abort::Undecoded));
        assert_eq!(abort(data | ISV | S1PTW), Class::Abort(Abort::Walk));
        assert_eq!(
            abort(data | CM | WNR),
            Class::Abort(Abort::CacheMaintenance)
        );
        let fetch = INSTRUCTION_ABORT << CLASS | IL;
        assert_eq!(abort(fetch), Class::Abort(Abort::Fetch));
        assert_eq!(external_abort(data | IL | WNR | 7), data | IL | WNR | 0x10);
        assert_eq!(from_level(fetch, true) >> CLASS, 0x21);
        assert_eq!(from_level(fetch, false), fetch);
        assert_eq!(from_level(undefined(fetch), true), IL);
    }

    #[test]
    fn system_registers() {
        // msr S3_4_C14_C1_0 (CNTHCTL_EL2), x9
        let esr = SYS_REG << CLASS | IL | 3 << 20 | 4 << 14 | 14 << 10 | 9 << 5 | 1 << 1;
        let Class::SysReg(access) = decode(esr) else {
            panic!("not a system register");
        };
        assert_eq!((access.id, access.write, access.reg), (0xe708, true, 9));
        assert_eq!(access.to_string(), "write of S3_4_C14_C1_0");
    }

    /// `MRS` of `id` to X9 or `MSR` of it from there, as it exits.
    fn sys_reg(id: u16, write: bool) -> SysReg {
        let id = u64::from(id);
        let (op0, op1, crn) = (id >> 14, id >> 11 & 7, id >> 7 & 0xf);
        let (crm, op2) = (id >> 3 & 0xf, id & 7);
        let iss = op0 << 20 | op2 << 17 | op1 << 14 | crn << 10 | 9 << 5 | crm << 1;
        let class = decode(SYS_REG << CLASS | IL | iss | u64::from(!write));
        let Class::SysReg(access) = class else {
            panic!("{class:?}");
        };
        access
    }

    #[test]
    fn a_register_has_one_owner_read_or_written() {
        for (id, el2, owner) in [
            (CNTHCTL_EL2, true, Owner::Framework),
            (CNTHCTL_EL2, false, Owner::Undefined),
            (0xc523, false, Owner::Zero),
            (0xc527, true, Owner::Zero),
            (0xc524, true, Owner::Undefined),
        ] {
            for write in [false, true] {
                let access = sys_reg(id, write);
                assert_eq!((access.id, access.write, access.reg), (id, write, 9));
                assert_eq!(access.owner(el2), owner, "{access}");
            }
        }
        assert_eq!(
            sys_reg(CNTHCTL_EL2, false).to_string(),
            "read of S3_4_C14_C1_0"
        );
    }

    #[test]
    fn the_rest() {
        assert_eq!(decode(HVC << CLASS | IL), Class::Hvc);
        assert_eq!(decode(SMC << CLASS | IL), Class::Smc);
        assert_eq!(decode(WAIT << CLASS | IL), Class::Wait);
        assert_eq!(decode(0x3c << CLASS), Class::Other(0x3c));
    }
}
