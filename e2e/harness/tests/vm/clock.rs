//! The guest's date, which it has from its VMM: without one Linux starts in
//! the past, where certificates are not valid yet.

use anyhow::Result;
use e2e_harness::Vm;
use std::time::{SystemTime, UNIX_EPOCH};

/// In seconds: the clock a guest boots with has no fractions of one.
const MARGIN: u64 = 5;

#[test]
fn the_date_is_the_hosts() -> Result<()> {
    let vm = Vm::boot("")?;
    let guest: u64 = vm.exec("date +%s")?.trim().parse()?;
    let host = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    assert!(
        guest.abs_diff(host) <= MARGIN,
        "{guest}, on the host {host}"
    );
    vm.power_off()
}
