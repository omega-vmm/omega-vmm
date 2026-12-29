//! What a device on a PCIe link sends the VMM.

#![no_main]

use libfuzzer_sys::fuzz_target;
use pci_spec::Bdf;
use pci_spec::ats::Translation;
use pcie_link::tlp::{self, Completion, DeviceRequest, Request};
use pcie_link::{Upstream, serve};

struct Memory;

impl Upstream for Memory {
    fn read(&mut self, _: Bdf, _: u64, data: &mut [u8]) -> bool {
        data.fill(0xa5);
        true
    }

    fn write(&mut self, _: Bdf, _: u64, _: &[u8]) {}

    fn is_msi(&self, addr: u64) -> bool {
        addr >> 20 == 0xfee
    }

    fn msi(&mut self, _: u64, _: u32) {}

    fn translate(&mut self, _: Bdf, addr: u64, _: bool) -> Option<Translation> {
        (addr & 0x1000 == 0).then_some(Translation::NONE)
    }

    fn read_translated(&mut self, _: Bdf, addr: u64, data: &mut [u8]) -> bool {
        data.fill(0);
        addr & 0x1000 == 0
    }
}

fuzz_target!(|bytes: &[u8]| {
    let dws: Vec<u32> = (bytes.chunks_exact(4))
        .map(|b| u32::from_be_bytes(b.try_into().unwrap()))
        .collect();
    if dws.is_empty() {
        return;
    }
    if tlp::is_completion(&dws)
        && let Ok(cpl) = Completion::decode(&dws)
    {
        cpl.bytes(u64::from(cpl.lower_addr), 4);
        assert_eq!(Completion::decode(&cpl.encode()), Ok(cpl));
    }
    if let Ok((req, requester, tag)) = Request::decode(&dws)
        // All 2^64 bytes, which the VMM never asks for.
        && !matches!(req, Request::Invalidate { size: 0, .. })
    {
        let encoded = req.encode(requester, tag);
        tlp::header(&encoded);
        let again = Request::decode(&encoded);
        assert_eq!(again.map(|(req, ..)| req), Ok(req));
    }
    if let Ok(req) = DeviceRequest::decode(&dws) {
        assert_eq!(DeviceRequest::decode(&req.encode()), Ok(req));
    }
    for reply in serve(&mut Memory, &dws) {
        Completion::decode(&reply).expect("the port sends completions");
    }
});
