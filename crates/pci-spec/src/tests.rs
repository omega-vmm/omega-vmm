use super::*;

#[test]
fn bdf_ids() {
    let b = Bdf::new(0x12, 3, 5);
    assert_eq!(b.id(), 0x121d);
    assert_eq!(Bdf::from_id(0x121d), b);
    assert_eq!(b.to_string(), "12:03.5");
}

#[test]
fn walks_capabilities() {
    let mut cfg = [0_u32; 64];
    cfg[1] = STATUS_CAP_LIST;
    cfg[13] = 0x40;
    cfg[16] = 0x50_00 | u32::from(CAP_PCIE);
    cfg[20] = 0x40_00 | u32::from(CAP_MSIX);
    let read = |reg: u16| cfg[usize::from(reg / 4)];
    assert_eq!(caps(read).count(), 48, "a loop ends");
    assert_eq!(find_cap(read, CAP_MSIX), Some(0x50));
    cfg[20] &= 0xff;
    let read = |reg: u16| cfg[usize::from(reg / 4)];
    assert_eq!(
        caps(read).collect::<Vec<_>>(),
        [(CAP_PCIE, 0x40), (CAP_MSIX, 0x50)]
    );
    assert_eq!(find_cap(read, CAP_VENDOR), None);
    cfg[1] = 0;
    assert_eq!(caps(|reg| cfg[usize::from(reg / 4)]).count(), 0);
}
