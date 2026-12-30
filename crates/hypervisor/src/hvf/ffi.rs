//! Hypervisor.framework's functions and constants, from its headers.

use anyhow::{Result, bail};
use std::ffi::c_void;

pub(super) type Return = i32;
/// An `os_object`, which `os_release` frees.
pub(super) type Config = *mut c_void;

pub(super) const SUCCESS: Return = 0;
const BUSY: Return = 0xfae9_4002_u32.cast_signed();
const BAD_ARGUMENT: Return = 0xfae9_4003_u32.cast_signed();
const NO_RESOURCES: Return = 0xfae9_4005_u32.cast_signed();
const NO_DEVICE: Return = 0xfae9_4006_u32.cast_signed();
pub(super) const DENIED: Return = 0xfae9_4007_u32.cast_signed();
const UNSUPPORTED: Return = 0xfae9_400f_u32.cast_signed();

/// `hv_memory_flags_t`: the guest may read, write and execute.
pub(super) const MEMORY_RWX: u64 = 1 << 0 | 1 << 1 | 1 << 2;

/// `hv_reg_t`: X0 to X30 are 0 to 30.
pub(super) const REG_PC: u32 = 31;
pub(super) const REG_CPSR: u32 = 34;

/// `hv_exit_reason_t`.
pub(super) const EXIT_CANCELED: u32 = 0;
pub(super) const EXIT_EXCEPTION: u32 = 1;

/// `hv_vcpu_exit_t`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub(super) struct Exit {
    pub reason: u32,
    pub syndrome: u64,
    pub virtual_address: u64,
    pub physical_address: u64,
}

// Linked by the build script.
unsafe extern "C" {
    pub(super) fn os_release(object: *mut c_void);

    pub(super) fn hv_vm_get_max_vcpu_count(count: *mut u32) -> Return;
    pub(super) fn hv_vm_config_create() -> Config;
    pub(super) fn hv_vm_config_get_max_ipa_size(bits: *mut u32) -> Return;
    pub(super) fn hv_vm_config_set_ipa_size(config: Config, bits: u32) -> Return;
    pub(super) fn hv_vm_config_get_el2_supported(supported: *mut bool) -> Return;
    pub(super) fn hv_vm_config_set_el2_enabled(config: Config, enabled: bool) -> Return;
    pub(super) fn hv_vm_create(config: Config) -> Return;
    pub(super) fn hv_vm_destroy() -> Return;
    pub(super) fn hv_vm_map(addr: *mut c_void, ipa: u64, size: usize, flags: u64) -> Return;
    pub(super) fn hv_vm_unmap(ipa: u64, size: usize) -> Return;

    pub(super) fn hv_gic_config_create() -> Config;
    pub(super) fn hv_gic_config_set_distributor_base(config: Config, ipa: u64) -> Return;
    pub(super) fn hv_gic_config_set_redistributor_base(config: Config, ipa: u64) -> Return;
    pub(super) fn hv_gic_config_set_msi_region_base(config: Config, ipa: u64) -> Return;
    pub(super) fn hv_gic_config_set_msi_interrupt_range(
        config: Config,
        base: u32,
        count: u32,
    ) -> Return;
    pub(super) fn hv_gic_create(config: Config) -> Return;
    #[cfg(test)]
    pub(super) fn hv_gic_get_spi_interrupt_range(base: *mut u32, count: *mut u32) -> Return;
    pub(super) fn hv_gic_set_spi(intid: u32, level: bool) -> Return;
    pub(super) fn hv_gic_send_msi(address: u64, intid: u32) -> Return;

    pub(super) fn hv_vcpu_create(vcpu: *mut u64, exit: *mut *const Exit, config: Config) -> Return;
    pub(super) fn hv_vcpu_destroy(vcpu: u64) -> Return;
    pub(super) fn hv_vcpu_run(vcpu: u64) -> Return;
    pub(super) fn hv_vcpus_exit(vcpus: *const u64, count: u32) -> Return;
    pub(super) fn hv_vcpu_get_reg(vcpu: u64, reg: u32, value: *mut u64) -> Return;
    pub(super) fn hv_vcpu_set_reg(vcpu: u64, reg: u32, value: u64) -> Return;
    pub(super) fn hv_vcpu_get_sys_reg(vcpu: u64, reg: u16, value: *mut u64) -> Return;
    pub(super) fn hv_vcpu_set_sys_reg(vcpu: u64, reg: u16, value: u64) -> Return;
    pub(super) fn hv_vcpu_set_trap_debug_reg_accesses(vcpu: u64, trap: bool) -> Return;
}

/// `what` failed unless `result` is success.
pub(super) fn check(result: Return, what: &str) -> Result<()> {
    let why = match result {
        SUCCESS => return Ok(()),
        BUSY => "busy",
        BAD_ARGUMENT => "bad argument",
        NO_RESOURCES => "no resources",
        NO_DEVICE => "no VM",
        DENIED => "denied",
        UNSUPPORTED => "unsupported",
        _ => "error",
    };
    bail!("{what}: {why} ({result:#x})")
}
