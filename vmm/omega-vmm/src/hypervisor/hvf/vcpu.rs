//! One vCPU: its registers, and what the VMM does of each instruction that
//! exits.

use super::Doorbells;
use super::ffi::{self, Exit as RawExit, REG_CPSR, REG_PC, check};
use super::power::{Outcome, Power, Start};
use super::syndrome::{self, Abort, Class, Owner, SysReg};
use crate::arch::topology::mpidr;
use crate::hypervisor::{self, Ran, mmio_read, mmio_write};
use crate::vcpu_exits::{Access, Device};
use anyhow::{Result, bail};
use log::{debug, warn};
use std::collections::BTreeSet;
use std::ptr;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use vm_device::device_manager::IoManager;

const MPIDR_EL1: u16 = 0xc005;
const ID_AA64PFR1_EL1: u16 = 0xc021;
const ID_AA64SMFR0_EL1: u16 = 0xc025;
const SCTLR_EL1: u16 = 0xc080;
const CNTV_CTL_EL0: u16 = 0xdf19;
const SCTLR_EL2: u16 = 0xe080;
const HCR_EL2: u16 = 0xe088;

/// `ID_AA64PFR1_EL1`'s SME field.
const SME: u64 = 0xf << 24;
/// Always 1 in an MPIDR.
const MPIDR_RES1: u64 = 1 << 31;

/// PSTATE's modes, and its masks of interrupts, debug exceptions and `SError`.
const MODE: u64 = 0xf;
const EL1H: u64 = 0b0101;
const EL2H: u64 = 0b1001;
const AARCH32: u64 = 1 << 4;
const DAIF: u64 = 0xf << 6;
const PAN: u64 = 1 << 22;
/// What an exception leaves of PSTATE: the condition flags, PAN and DIT.
const KEPT: u64 = 0xf << 28 | 1 << 24 | PAN;
/// `HCR_EL2`'s TGE and TEA: EL2 takes the exceptions of EL0, and external
/// aborts.
const TO_EL2: u64 = 1 << 27 | 1 << 37;
/// `SCTLR_ELx`'s SPAN: PAN is not set on an exception.
const SPAN: u64 = 1 << 23;

/// Where one exception level keeps an exception: `ESR`, `FAR`, `ELR`, `SPSR`,
/// `VBAR` and `SCTLR`.
struct ExceptionRegs {
    esr: u16,
    far: u16,
    elr: u16,
    spsr: u16,
    vbar: u16,
    sctlr: u16,
    mode: u64,
}

const EL1: ExceptionRegs = ExceptionRegs {
    esr: 0xc290,
    far: 0xc300,
    elr: 0xc201,
    spsr: 0xc200,
    vbar: 0xc600,
    sctlr: SCTLR_EL1,
    mode: EL1H,
};

const EL2: ExceptionRegs = ExceptionRegs {
    esr: 0xe290,
    far: 0xe300,
    elr: 0xe201,
    spsr: 0xe200,
    vbar: 0xe600,
    sctlr: SCTLR_EL2,
    mode: EL2H,
};

/// What the vCPUs have in common.
#[derive(Debug)]
pub(super) struct Shared {
    pub doorbells: Doorbells,
    pub power: Power,
    /// The system registers the guest was told are undefined, read or
    /// written.
    pub undefined: Mutex<BTreeSet<(u16, bool)>>,
}

/// vCPU `n` of the VM there is, with EL2 if the VM has it.
#[derive(Debug)]
pub(crate) struct Seed {
    pub(super) n: u8,
    pub(super) el2: bool,
    pub(super) shared: Arc<Shared>,
}

/// What stops a vCPU: its ID, and where it waits while off.
#[derive(Debug)]
pub(crate) struct Kicker(u64, Arc<Shared>);

/// A vCPU, which only the thread that made it can use.
#[derive(Debug)]
pub(crate) struct Vcpu {
    id: u64,
    exit: *const RawExit,
    n: u8,
    el2: bool,
    /// Until PSCI turns it on.
    off: bool,
    /// The registers a CPU needs reset to start again.
    reset: Vec<(u16, u64)>,
    shared: Arc<Shared>,
}

impl hypervisor::Vcpu for Vcpu {
    type Seed = Seed;
    type Kicker = Kicker;

    fn new(Seed { n, el2, shared }: Seed) -> Result<Self> {
        let (mut id, mut exit) = (0, ptr::null());
        // SAFETY: it writes the ID and where the exits will be, and takes
        // no configuration.
        let created = unsafe { ffi::hv_vcpu_create(&raw mut id, &raw mut exit, ptr::null_mut()) };
        check(created, "creating a vCPU")?;
        let mut vcpu = Self {
            id,
            exit,
            n,
            el2,
            off: true,
            reset: Vec::new(),
            shared,
        };
        vcpu.set_sys_reg(MPIDR_EL1, MPIDR_RES1 | mpidr(n))?;
        // The framework shows SME to a guest whose EL2 has not its registers,
        // and Linux there hangs. KVM hides it too. Before macOS 15.2 there
        // is none to hide.
        let features = vcpu.sys_reg(ID_AA64PFR1_EL1)?;
        if features & SME != 0 {
            vcpu.set_sys_reg(ID_AA64PFR1_EL1, features & !SME)?;
            vcpu.set_sys_reg(ID_AA64SMFR0_EL1, 0)?;
        }
        // SAFETY: the vCPU is this thread's.
        let own = unsafe { ffi::hv_vcpu_set_trap_debug_reg_accesses(id, false) };
        check(own, "giving the guest its debug registers")?;
        let el2_regs: &[u16] = if el2 { &[SCTLR_EL2, HCR_EL2] } else { &[] };
        for &reg in [SCTLR_EL1, CNTV_CTL_EL0].iter().chain(el2_regs) {
            vcpu.reset.push((reg, vcpu.sys_reg(reg)?));
        }
        Ok(vcpu)
    }

    fn kicker(&self) -> Kicker {
        Kicker(self.id, Arc::clone(&self.shared))
    }

    fn run(&mut self, io: &IoManager, exited: impl FnOnce()) -> Result<Ran> {
        if self.off {
            let Some(start) = self.shared.power.wait(self.n) else {
                return Ok(Ran::Nothing);
            };
            self.start(start)?;
            self.off = false;
        }
        let exit = self.enter()?;
        exited();
        self.handle(&exit, io)
    }

    fn kick(Kicker(id, shared): &Kicker, _: &JoinHandle<()>) {
        shared.power.stop();
        // One that is not in the guest exits as it next enters.
        // SAFETY: it reads the one ID, which may be of none.
        unsafe { ffi::hv_vcpus_exit(ptr::from_ref(id), 1) };
    }
}

impl Vcpu {
    /// As a CPU is that firmware starts: at the highest exception level it
    /// has, with its MMU and interrupts off.
    fn start(&self, start: Start) -> Result<()> {
        for &(reg, value) in &self.reset {
            self.set_sys_reg(reg, value)?;
        }
        let mode = if self.el2 { EL2H } else { EL1H };
        self.set_reg(REG_CPSR, DAIF | mode)?;
        self.set_reg(REG_PC, start.entry)?;
        self.set_reg(0, start.context)
    }

    /// Runs the guest until it exits.
    fn enter(&mut self) -> Result<RawExit> {
        // SAFETY: the vCPU is this thread's.
        check(unsafe { ffi::hv_vcpu_run(self.id) }, "running a vCPU")?;
        // SAFETY: the framework keeps it as long as the vCPU, and writes it
        // only as the vCPU runs.
        Ok(unsafe { self.exit.read() })
    }

    fn handle(&mut self, exit: &RawExit, io: &IoManager) -> Result<Ran> {
        match exit.reason {
            ffi::EXIT_CANCELED => return Ok(Ran::Nothing),
            ffi::EXIT_EXCEPTION => {}
            reason => bail!("unhandled vCPU exit {reason}"),
        }
        match syndrome::decode(exit.syndrome) {
            Class::Access(access) => self.access(exit.physical_address, access, io),
            Class::Abort(abort) => {
                if abort == Abort::CacheMaintenance {
                    self.advance()?;
                } else {
                    debug!(
                        "{abort:?} at {:#x} for {:#x}: no device takes it",
                        self.reg(REG_PC)?,
                        exit.physical_address
                    );
                    let esr = syndrome::external_abort(exit.syndrome);
                    self.inject(esr, exit.virtual_address)?;
                }
                Ok(Ran::Nothing)
            }
            Class::Hvc => {
                // Past it already. With EL2 it is the guest's own, and
                // does not come here.
                if self.el2 {
                    self.set_reg(0, u64::MAX)?;
                    return Ok(Ran::Nothing);
                }
                self.call()
            }
            Class::Smc => {
                self.advance()?;
                self.call()
            }
            Class::SysReg(access) => {
                self.sys_reg_access(access, exit)?;
                Ok(Ran::Nothing)
            }
            Class::Wait => {
                self.advance()?;
                Ok(Ran::Nothing)
            }
            Class::Other(class) => bail!(
                "unhandled exception {class:#x} at {:#x}: syndrome {:#x}, address {:#x}",
                self.reg(REG_PC)?,
                exit.syndrome,
                exit.physical_address
            ),
        }
    }

    /// A load or store of a device's.
    fn access(&self, addr: u64, access: syndrome::Access, io: &IoManager) -> Result<Ran> {
        let mut data = [0; 8];
        let data = &mut data[..access.size];
        let ran = if access.write {
            let value = self.general(access.reg)?.to_le_bytes();
            data.copy_from_slice(&value[..access.size]);
            Ran::Access(self.write(io, addr, data), Access::Write)
        } else {
            let device = mmio_read(io, addr, data);
            self.set_general(access.reg, access.extend(data))?;
            Ran::Access(device, Access::Read)
        };
        self.advance()?;
        Ok(ran)
    }

    /// A write of a device's, or of a doorbell, which wants no lock of the
    /// devices.
    fn write(&self, io: &IoManager, addr: u64, data: &[u8]) -> Device {
        let doorbells = self.shared.doorbells.read().unwrap();
        if let Some(fd) = doorbells.get(&addr) {
            // It fails only when it has more to say than it can count.
            drop(fd.write(1));
            return Device::at_address(addr, true);
        }
        drop(doorbells);
        mmio_write(io, addr, data)
    }

    fn call(&mut self) -> Result<Ran> {
        let mut args = [0; 4];
        for (n, arg) in (0..).zip(&mut args) {
            *arg = self.reg(n)?;
        }
        Ok(match self.shared.power.call(self.n, args) {
            Outcome::Return(value) => {
                self.set_reg(0, value.cast_unsigned())?;
                Ran::Nothing
            }
            Outcome::Off => {
                self.off = true;
                Ran::Nothing
            }
            Outcome::Stop(exit) => Ran::Stop(exit),
        })
    }

    /// An access to a system register that the framework leaves to us, which
    /// is few of them. With EL2 it aborts the VMM, as of macOS 15.2, for a
    /// read of `MDRAR_EL1` or a write of `ICC_ASGI1R_EL1`, which never come
    /// here: `--nested`'s help says so. Linux does neither.
    fn sys_reg_access(&self, access: SysReg, exit: &RawExit) -> Result<()> {
        match (access.owner(self.el2), access.write) {
            (Owner::Framework, true) => {
                self.set_sys_reg(access.id, self.general(access.reg)?)?;
            }
            (Owner::Framework, false) => {
                self.set_general(access.reg, self.sys_reg(access.id)?)?;
            }
            (Owner::Zero, true) => {}
            (Owner::Zero, false) => self.set_general(access.reg, 0)?,
            (Owner::Undefined, _) => {
                // Once each: a guest that tries one may do so for ever.
                let mut undefined = self.shared.undefined.lock().unwrap();
                if undefined.insert((access.id, access.write)) {
                    warn!("undefined {access} at {:#x}", self.reg(REG_PC)?);
                }
                drop(undefined);
                return self.inject(syndrome::undefined(exit.syndrome), 0);
            }
        }
        self.advance()
    }

    /// Has the guest take an exception of `esr`, whose class is as if from
    /// a lower exception level, and `far`.
    fn inject(&self, esr: u64, far: u64) -> Result<()> {
        let cpsr = self.reg(REG_CPSR)?;
        let from = cpsr & MODE;
        let in_el2 = self.el2 && cpsr & AARCH32 == 0 && from >> 2 == 2;
        let to = if in_el2 || (self.el2 && self.sys_reg(HCR_EL2)? & TO_EL2 != 0) {
            EL2
        } else {
            EL1
        };
        let same = cpsr & AARCH32 == 0 && from >> 2 == to.mode >> 2;
        let vector = match (same, cpsr & AARCH32 != 0, from & 1) {
            (true, _, 0) => 0,
            (true, _, _) => 0x200,
            (false, false, _) => 0x400,
            (false, true, _) => 0x600,
        };
        let mut pstate = cpsr & KEPT | DAIF | to.mode;
        if self.sys_reg(to.sctlr)? & SPAN == 0 {
            pstate |= PAN;
        }
        self.set_sys_reg(to.esr, syndrome::from_level(esr, same))?;
        self.set_sys_reg(to.far, far)?;
        self.set_sys_reg(to.elr, self.reg(REG_PC)?)?;
        self.set_sys_reg(to.spsr, cpsr)?;
        self.set_reg(REG_PC, handler(self.sys_reg(to.vbar)?, vector))?;
        self.set_reg(REG_CPSR, pstate)
    }

    /// Goes past the instruction that exited.
    fn advance(&self) -> Result<()> {
        self.set_reg(REG_PC, next(self.reg(REG_PC)?))
    }

    /// General register `n` as an instruction names it: 31 is zero.
    fn general(&self, n: u8) -> Result<u64> {
        if n == 31 { Ok(0) } else { self.reg(n.into()) }
    }

    fn set_general(&self, n: u8, value: u64) -> Result<()> {
        if n == 31 {
            Ok(())
        } else {
            self.set_reg(n.into(), value)
        }
    }

    fn reg(&self, reg: u32) -> Result<u64> {
        let mut value = 0;
        // SAFETY: the vCPU is this thread's, and it writes the value.
        let got = unsafe { ffi::hv_vcpu_get_reg(self.id, reg, &raw mut value) };
        check(got, "reading a register")?;
        Ok(value)
    }

    fn set_reg(&self, reg: u32, value: u64) -> Result<()> {
        // SAFETY: the vCPU is this thread's.
        let set = unsafe { ffi::hv_vcpu_set_reg(self.id, reg, value) };
        check(set, "writing a register")
    }

    fn sys_reg(&self, reg: u16) -> Result<u64> {
        let mut value = 0;
        // SAFETY: the vCPU is this thread's, and it writes the value.
        let got = unsafe { ffi::hv_vcpu_get_sys_reg(self.id, reg, &raw mut value) };
        check(got, &format!("reading system register {reg:#x}"))?;
        Ok(value)
    }

    fn set_sys_reg(&self, reg: u16, value: u64) -> Result<()> {
        // SAFETY: the vCPU is this thread's.
        let set = unsafe { ffi::hv_vcpu_set_sys_reg(self.id, reg, value) };
        check(set, &format!("writing system register {reg:#x}"))
    }
}

/// Where the exception of offset `vector` is handled, by a `VBAR` whose low
/// bits are RES0. The guest sets both it and the PC, to anything.
const fn handler(vbar: u64, vector: u64) -> u64 {
    (vbar & !0x7ff).wrapping_add(vector)
}

/// The instruction after `pc`'s.
const fn next(pc: u64) -> u64 {
    pc.wrapping_add(4)
}

impl Drop for Vcpu {
    fn drop(&mut self) {
        // SAFETY: the vCPU is this thread's, and nothing uses it after.
        let destroyed = unsafe { ffi::hv_vcpu_destroy(self.id) };
        if let Err(e) = check(destroyed, "destroying a vCPU") {
            warn!("{e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_of_a_guests_choosing_wrap() {
        assert_eq!(handler(0x8000_0800, 0x200), 0x8000_0a00);
        assert_eq!(handler(!0, 0x600), 0xffff_ffff_ffff_fe00);
        assert_eq!(next(0x8000_0000), 0x8000_0004);
        assert_eq!(next(!3), 0);
    }
}
