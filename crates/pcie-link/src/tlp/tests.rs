use super::*;

#[test]
fn header_fields_take_their_own_bits() {
    let h = Header {
        dw0: Dw0 {
            fmt: FMT_4DW | FMT_DATA,
            ty: TYPE_MEM,
            tc: 5,
            attr: 0b101,
            poisoned: true,
            at: AT_TRANSLATED,
            length: 0,
        },
        requester: Bdf::from_id(0x1234),
        tag: 0xab,
        be: be(0x3, 0xc),
    };
    let [dw0, dw1] = h.encode();
    assert_eq!(dw0, 0x6054_5800);
    assert_eq!(dw1, 0x1234_abc3);
    assert_eq!(Header::decode(dw0, dw1), h);
    assert_eq!((h.first_be(), h.last_be(), h.dw0.dws()), (0x3, 0xc, 1024));
}

#[test]
fn splits_unaligned_accesses() {
    let p: Vec<_> = dws(0x2, 4).collect();
    assert_eq!(p, vec![(0x0, 2, 2), (0x4, 0, 2)]);
    let p: Vec<_> = dws(0x8, 8).collect();
    assert_eq!(p, vec![(0x8, 0, 4), (0xc, 0, 4)]);
    assert_eq!(byte_enables(2, 2), 0b1100);
    assert_eq!(byte_enables(0, 4), 0b1111);
}

#[test]
fn a_byte_range_is_one_request() {
    let read = Request::read(0x1002, 8);
    let want = Request::MemRd {
        addr: 0x1000,
        len: 3,
        first_be: 0b1100,
        last_be: 0b0011,
    };
    assert_eq!(read, want);
    assert_eq!(Request::read(0x1004, 4), Request::mem_rd(0x1004, 0xf));
    let write = Request::write(0x1006, &[1, 2, 3]);
    let want = Request::MemWr {
        addr: 0x1004,
        first_be: 0b1100,
        last_be: 0b0001,
        data: vec![0x0201_0000, 0x03],
    };
    assert_eq!(write, want);
    let tlp = write.encode(Bdf::new(0, 0, 0), 0);
    assert_eq!(tlp[0], 0x4000_0002);
    assert_eq!(tlp[1] & 0xff, 0b0001_1100);
    assert_eq!(&tlp[3..], [0x0000_0102, 0x0300_0000], "byte 0 first");
}

#[test]
fn requests_round_trip() {
    let (bdf, root) = (Bdf::new(1, 0, 3), Bdf::new(0, 0, 0));
    for req in [
        Request::CfgRd {
            bdf,
            reg: 0x104,
            be: 0b1100,
        },
        Request::CfgWr {
            bdf,
            reg: 0x10,
            be: 0xf,
            data: 0x1234_5678,
        },
        Request::mem_rd(0x9000_0004, 0x1),
        Request::mem_wr(0x1_0000_0008, 0xf, 7),
        Request::read(0x9000_0006, 8),
        Request::write(0x1_0000_0001, &[1, 2, 3, 4, 5, 6, 7, 8]),
    ] {
        let tlp = req.encode(root, 9);
        assert_eq!(Request::decode(&tlp), Ok((req, root, 9)));
    }
    let cpl = Completion {
        completer: bdf,
        status: CplStatus::Success,
        byte_count: 4,
        requester: root,
        tag: 9,
        lower_addr: 0,
        tc: 3,
        attr: 0b101,
        poisoned: true,
        data: vec![0x1122_3344, 0x5566_7788],
    };
    assert!(Request::decode(&cpl.encode()).is_err());
    let short = [0x2000_0001, 0x0000_000f, 0];
    assert!(Request::decode(&short).is_err(), "a 4 DW header");
    assert_eq!(Completion::decode(&cpl.encode()), Ok(cpl));
}

#[test]
fn invalidate_requests_are_messages_routed_by_id() {
    let (dev, root) = (Bdf::new(2, 0, 1), Bdf::new(0, 0, 0));
    let req = Request::Invalidate {
        device: dev,
        itag: 5,
        addr: 0x12_3440_0000,
        size: 0x20_0000,
    };
    let tlp = req.encode(root, 0);
    assert_eq!(
        tlp,
        [0x7200_0002, 0x0000_0501, 0x0201_0000, 0, 0x12, 0x344f_f800]
    );
    assert!(req.is_posted());
    assert_eq!(Request::decode(&tlp), Ok((req, root, 0)));
}

#[test]
fn device_requests_carry_their_address_type() {
    let dev = Bdf::new(2, 0, 1);
    let translate = [0x2000_0402, 0x0201_07ff, 0, 0x1234_5001];
    assert_eq!(
        DeviceRequest::decode(&translate),
        Ok(DeviceRequest::Translate {
            requester: dev,
            tag: 7,
            addr: 0x1234_5000,
            write: false,
        })
    );
    let read = [0x2000_0801, 0x0201_000f, 0, 0x1234_5008];
    assert_eq!(
        DeviceRequest::decode(&read),
        Ok(DeviceRequest::Read {
            requester: dev,
            tag: 0,
            addr: 0x1234_5008,
            len: 4,
            translated: true,
        })
    );
    let done = [0x3200_0000, 0x0201_0002, 0x0000_0001, 1 << 5];
    assert_eq!(
        DeviceRequest::decode(&done),
        Ok(DeviceRequest::InvalidateCompletion {
            requester: dev,
            itags: 1 << 5,
            count: 1,
        })
    );
    assert!(DeviceRequest::decode(&[0x2000_0c01, 0x0201_000f, 0, 0]).is_err());
    let across_pages = [0x0000_0002, 0x0201_00ff, 0x0000_0ffc];
    assert!(DeviceRequest::decode(&across_pages).is_err());
}

#[test]
fn device_requests_route_on_as_they_came() {
    let requester = Bdf::new(2, 0, 1);
    let reqs = [
        DeviceRequest::Read {
            requester,
            tag: 9,
            addr: 0x1_2345_6780,
            len: 128,
            translated: true,
        },
        DeviceRequest::Write {
            requester,
            addr: 0x8000_0003,
            data: vec![1, 2, 3, 4, 5, 6],
            translated: false,
        },
        DeviceRequest::Write {
            requester,
            addr: 0x8000_0000,
            data: Vec::new(),
            translated: false,
        },
        DeviceRequest::Write {
            requester,
            addr: !7,
            data: vec![1; 8],
            translated: false,
        },
        DeviceRequest::Translate {
            requester,
            tag: 1,
            addr: 0x4000,
            write: false,
        },
        DeviceRequest::InvalidateCompletion {
            requester,
            itags: 0x30,
            count: 2,
        },
        DeviceRequest::Read {
            requester,
            tag: 2,
            addr: 0x8000_0004,
            len: 0,
            translated: false,
        },
        DeviceRequest::Read {
            requester,
            tag: 3,
            addr: 0x8000_0003,
            len: 6,
            translated: false,
        },
        DeviceRequest::Error {
            requester,
            severity: Severity::Correctable,
        },
        DeviceRequest::Error {
            requester,
            severity: Severity::NonFatal,
        },
        DeviceRequest::Error {
            requester,
            severity: Severity::Fatal,
        },
    ];
    for req in reqs {
        assert_eq!(DeviceRequest::decode(&req.encode()), Ok(req));
    }
}

#[test]
fn translation_completions_carry_one_entry() {
    let (dev, root) = (Bdf::new(2, 0, 1), Bdf::new(0, 0, 0));
    let t = Translation {
        addr: 0x8000_0000,
        size: 0x1000,
        read: true,
        write: true,
        untranslated_only: false,
    };
    let cpl = Completion::decode(&translation_completion(root, dev, 3, Some(t))).unwrap();
    assert_eq!(
        (cpl.status, cpl.byte_count, cpl.lower_addr),
        (CplStatus::Success, 8, 56)
    );
    let entry = [cpl.data[0].swap_bytes(), cpl.data[1].swap_bytes()];
    assert_eq!(Translation::from_entry(entry), t);
    let ur = Completion::decode(&translation_completion(root, dev, 3, None)).unwrap();
    assert_eq!(
        (ur.status, ur.data.len()),
        (CplStatus::UnsupportedRequest, 0)
    );
}

/// 2.2.8.3: `ERR_FATAL` is 0x33, not the code after `ERR_NONFATAL`.
#[test]
fn error_messages_are_routed_to_the_root_complex() {
    let error = DeviceRequest::Error {
        requester: Bdf::new(2, 0, 1),
        severity: Severity::Fatal,
    };
    assert_eq!(error.encode(), [0x3000_0000, 0x0201_0033, 0, 0]);
}

#[test]
fn only_non_posted_requests_are_completed_with_ur() {
    let dev = Bdf::new(2, 0, 1);
    let tlp = |dw0| vec![dw0, 0x0201_050f, 0x1000, 0, 0];
    for (dw0, name) in [
        (0x0100_0001, "MRdLk"),
        (0x0200_0001, "IORd"),
        (0x4200_0001, "IOWr"),
        (0x0500_0001, "CfgRd1"),
        (0x4c00_0001, "FetchAdd"),
        (0x4d00_0001, "Swap"),
        (0x4e00_0002, "CAS"),
        (0x5b00_0001, "DMWr"),
    ] {
        let cpl = unsupported_request(crate::ROOT, &tlp(dw0)).expect(name);
        let cpl = Completion::decode(&cpl).unwrap();
        let ur = CplStatus::UnsupportedRequest;
        assert_eq!((cpl.status, cpl.requester, cpl.tag), (ur, dev, 5), "{name}");
        assert_eq!(cpl.byte_count, 4, "{name}");
    }
    for (dw0, name) in [
        (0x3000_0000, "Msg"),
        (0x4000_0001, "MWr"),
        (0x0a00_0000, "Cpl"),
        (0x8c00_0000, "a prefix"),
    ] {
        assert_eq!(unsupported_request(crate::ROOT, &tlp(dw0)), None, "{name}");
    }
}

#[test]
fn a_completion_holds_whole_dws() {
    let (dev, root) = (Bdf::new(2, 0, 1), crate::ROOT);
    let data: Vec<u8> = (1..=5).collect();
    let cpls = read_completions(root, dev, 1, 0x103d, &data, 64);
    let cpls: Vec<_> = (cpls.iter())
        .map(|c| Completion::decode(c).unwrap())
        .collect();
    let fields = |c: &Completion| (c.lower_addr, c.byte_count, c.data.clone());
    assert_eq!(fields(&cpls[0]), (0x3d, 5, vec![0x0302_0100]));
    assert_eq!(fields(&cpls[1]), (0x40, 2, vec![0x0000_0504]));
    assert_eq!(cpls.len(), 2);
}

#[test]
fn completions_end_at_multiples_of_the_payload_size() {
    let (dev, root) = (Bdf::new(2, 0, 1), crate::ROOT);
    let data: Vec<u8> = (0..600_u32).map(|n| n as u8).collect();
    let cpls = read_completions(root, dev, 1, 0x10c0, &data, 256);
    let cpls: Vec<_> = (cpls.iter())
        .map(|c| Completion::decode(c).unwrap())
        .collect();
    let fields = |c: &Completion| (c.lower_addr, c.byte_count, c.data.len());
    let all: Vec<_> = cpls.iter().map(fields).collect();
    assert_eq!(
        all,
        [(0x40, 600, 16), (0, 536, 64), (0, 280, 64), (0, 24, 6)]
    );
    let got = cpls
        .iter()
        .flat_map(|c| &c.data)
        .flat_map(|d| d.to_le_bytes());
    assert!(got.eq(data));
}

#[test]
fn poisoned_writes_are_told_apart() {
    let write = DeviceRequest::Write {
        requester: Bdf::new(2, 0, 1),
        addr: 0x1000,
        data: vec![1; 4],
        translated: false,
    };
    let mut tlp = write.encode();
    tlp[0] |= 1 << 14;
    assert_eq!(DeviceRequest::decode(&tlp), Err(DecodeError::Poisoned(tlp)));
}
