use super::*;

/// A TLP of up to `N` DWs.
fn any_tlp<const N: usize>(dws: &[u32; N]) -> &[u32] {
    &dws[..kani::any_where(|n| *n <= N)]
}

#[kani::proof]
fn headers_round_trip() {
    // Bits 23, 19, 17, 16 and 15 of DW0 are not kept.
    let (dw0, dw1) = (kani::any::<u32>() & !0x008b_8000, kani::any());
    assert_eq!(Header::decode(dw0, dw1).encode(), [dw0, dw1]);
}

#[kani::proof]
#[kani::unwind(8)]
fn no_request_panics_the_decoder() {
    let dws: [u32; 6] = kani::any();
    std::mem::forget(Request::decode(any_tlp(&dws)));
}

#[kani::proof]
#[kani::unwind(8)]
fn no_completion_panics_the_decoder() {
    let dws: [u32; 5] = kani::any();
    std::mem::forget(Completion::decode(any_tlp(&dws)));
}

/// 2.2.7: whole DWs, not across a 4 KiB boundary.
#[kani::proof]
#[kani::unwind(10)]
fn a_read_stays_within_a_page() {
    let dws: [u32; 5] = kani::any();
    kani::assume(!Dw0::decode(dws[0]).has_data());
    let request = DeviceRequest::decode(any_tlp(&dws));
    if let Ok(DeviceRequest::Read { addr, len, .. }) = request {
        assert!(addr % 4 == 0 && len % 4 == 0 && len > 0);
        assert!((addr & 0xfff) + len as u64 <= 4096);
    }
    std::mem::forget(request);
}

/// The bytes its byte enables select, which are contiguous.
#[kani::proof]
#[kani::unwind(10)]
fn a_write_is_of_the_bytes_enabled() {
    let dws: [u32; 5] = kani::any();
    let h = Header::decode(dws[0], dws[1]);
    kani::assume(h.dw0.header_dws() == 3 && h.dw0.dws() == 2 && h.dw0.has_data());
    let request = DeviceRequest::decode(&dws);
    if let Ok(DeviceRequest::Write { addr, data, .. }) = &request {
        let byte: usize = kani::any_where(|b| *b < 8);
        let at = (u64::from(dws[2] & !3) + byte as u64).checked_sub(*addr);
        let written = at.and_then(|at| data.get(at as usize)).copied();
        let sent = (dws[3 + byte / 4] >> (24 - 8 * (byte % 4))) as u8;
        assert_eq!(written, (h.be >> byte & 1 != 0).then_some(sent));
    }
    std::mem::forget(request);
}

/// Table 2-38: from the first byte enabled to the last, or 1 if none is.
#[kani::proof]
#[kani::unwind(10)]
fn a_byte_count_spans_the_bytes_enabled() {
    let len: usize = kani::any_where(|n| (1..=1024).contains(n));
    let (first_be, last_be) = (kani::any_where(|b| *b < 16), kani::any_where(|b| *b < 16));
    kani::assume(if len == 1 {
        last_be == 0
    } else {
        first_be != 0 && last_be != 0
    });
    let enabled = |byte: usize| match byte / 4 {
        0 => first_be >> byte & 1 != 0,
        dw if dw == len - 1 => last_be >> (byte % 4) & 1 != 0,
        _ => true,
    };
    let count = byte_count(len, first_be, last_be) as usize;
    if first_be == 0 {
        assert_eq!(count, 1);
    } else {
        let first = (0..4).find(|&b| enabled(b)).unwrap();
        let last = (4 * len - 4..4 * len).rfind(|&b| enabled(b)).unwrap();
        assert_eq!(count, last + 1 - first);
    }
}

/// In order, each DW once, whatever the address.
#[kani::proof]
#[kani::unwind(6)]
fn dws_cover_an_access() {
    let addr: u64 = kani::any();
    let len: usize = kani::any_where(|n| *n <= 12);
    let mut done = 0;
    for (dw, at, n) in dws(addr, len) {
        assert!(dw % 4 == 0 && n > 0 && at + n <= 4);
        assert_eq!(dw + at as u64, addr.wrapping_add(done as u64));
        done += n;
    }
    assert_eq!(done, len);
}

/// In order, none across a 4 KiB boundary, whatever the address.
#[kani::proof]
#[kani::unwind(6)]
fn pages_cover_an_access() {
    let addr: u64 = kani::any();
    let len: usize = kani::any_where(|n| *n <= 3 * 4096);
    let mut done = 0;
    for (at, part) in pages(addr, len) {
        assert_eq!(at, addr.wrapping_add(done as u64));
        assert_eq!(part.start, done);
        assert!(!part.is_empty() && (at & 0xfff) as usize + part.len() <= 4096);
        done = part.end;
    }
    assert_eq!(done, len);
}
