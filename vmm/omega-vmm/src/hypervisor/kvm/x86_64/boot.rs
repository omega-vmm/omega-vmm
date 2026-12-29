//! Gives the boot CPU its registers.

use anyhow::Result;
use kvm_bindings::{kvm_fpu, kvm_regs, kvm_segment, kvm_sregs};
use kvm_ioctls::VcpuFd;
use vmm_machine::x86_64::boot::{Registers, Segment};

pub(super) fn set_registers(vcpu: &VcpuFd, r: &Registers) -> Result<()> {
    let mut sregs = vcpu.get_sregs()?;
    set_sregs(&mut sregs, r);
    vcpu.set_sregs(&sregs)?;
    vcpu.set_regs(&regs(r))?;
    vcpu.set_fpu(&fpu(r))?;
    Ok(())
}

/// `sregs` are as a reset leaves them.
fn set_sregs(sregs: &mut kvm_sregs, r: &Registers) {
    sregs.gdt.base = r.gdt;
    sregs.gdt.limit = r.gdt_limit;
    sregs.idt.base = 0;
    sregs.idt.limit = 0;
    let data = segment(r.data);
    sregs.cs = segment(r.cs);
    sregs.ds = data;
    sregs.es = data;
    sregs.fs = data;
    sregs.gs = data;
    sregs.ss = data;
    sregs.tr = segment(r.tr);
    sregs.cr3 = r.cr3;
    sregs.cr4 |= r.cr4;
    sregs.cr0 |= r.cr0;
    sregs.efer |= r.efer;
}

fn regs(r: &Registers) -> kvm_regs {
    kvm_regs {
        rflags: r.rflags,
        rip: r.rip,
        rsp: r.rsp,
        rbp: r.rbp,
        rsi: r.rsi,
        ..Default::default()
    }
}

fn fpu(r: &Registers) -> kvm_fpu {
    kvm_fpu {
        fcw: r.fcw,
        mxcsr: r.mxcsr,
        ..Default::default()
    }
}

/// A flat segment, with its descriptor's attributes.
fn segment(s: Segment) -> kvm_segment {
    let entry = s.descriptor;
    let bit = |n: u32| (entry >> n & 1) as u8;
    kvm_segment {
        base: 0,
        limit: 0xffff_ffff,
        selector: s.selector,
        type_: (entry >> 40 & 0xf) as u8,
        present: bit(47),
        dpl: (entry >> 45 & 3) as u8,
        db: bit(54),
        s: bit(44),
        l: bit(53),
        g: bit(55),
        avl: bit(52),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kvm_bindings::kvm_dtable;
    use vmm_machine::x86_64::boot::registers;

    #[test]
    fn gdt_segments_decode() {
        let r = registers(0);
        let cs = segment(r.cs);
        assert_eq!((cs.type_, cs.l, cs.db, cs.present, cs.s), (0xb, 1, 0, 1, 1));
        let ds = segment(r.data);
        assert_eq!((ds.type_, ds.l, ds.db, ds.g), (0x3, 0, 1, 1));
        let tr = segment(r.tr);
        assert_eq!((tr.type_, tr.s), (0xb, 0));
    }

    /// Every field, as a wrong one shows only in a guest that does not boot.
    #[test]
    fn the_boot_cpu_starts_in_long_mode() {
        let r = registers(0x10_0200);
        let flat = kvm_segment {
            limit: 0xffff_ffff,
            present: 1,
            g: 1,
            ..Default::default()
        };
        let cs = kvm_segment {
            selector: 0x08,
            type_: 0xb,
            s: 1,
            l: 1,
            ..flat
        };
        let data = kvm_segment {
            selector: 0x10,
            type_: 0x3,
            s: 1,
            db: 1,
            ..flat
        };
        let tr = kvm_segment {
            selector: 0x18,
            type_: 0xb,
            ..flat
        };
        let table = |base, limit| kvm_dtable {
            base,
            limit,
            ..Default::default()
        };
        let reset = kvm_sregs {
            cs: tr,
            ldt: data,
            idt: table(7, 0xffff),
            cr0: 0x6000_0010,
            cr2: 2,
            cr3: 3,
            cr4: 1 << 13,
            cr8: 8,
            efer: 1,
            apic_base: 0xfee0_0900,
            ..Default::default()
        };
        let expected = kvm_sregs {
            cs,
            ds: data,
            es: data,
            fs: data,
            gs: data,
            ss: data,
            tr,
            gdt: table(0x500, 31),
            idt: table(0, 0),
            cr0: 0xe000_0011,
            cr3: 0x9000,
            cr4: 1 << 13 | 1 << 5,
            efer: 0x501,
            ..reset
        };
        let mut sregs = reset;
        set_sregs(&mut sregs, &r);
        assert_eq!(sregs, expected);
        let expected = kvm_regs {
            rip: 0x10_0200,
            rflags: 2,
            rsp: 0x8ff0,
            rbp: 0x8ff0,
            rsi: 0x7000,
            ..Default::default()
        };
        assert_eq!(regs(&r), expected);
        let expected = kvm_fpu {
            fcw: 0x37f,
            mxcsr: 0x1f80,
            ..Default::default()
        };
        assert_eq!(fpu(&r), expected);
    }
}
