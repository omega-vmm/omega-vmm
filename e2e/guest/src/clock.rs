//! The guest's date, which it has from its VMM: without one Linux starts in
//! the past, where certificates are not valid yet.

use crate::check::ok;
use anyhow::{Result, ensure};
use std::time::{SystemTime, UNIX_EPOCH};

/// How far from the host's the date may be: the host's is of before the
/// guest booted.
const MARGIN: u64 = 60;

/// Checks the date against `host`, the host's in seconds since 1970.
pub fn run(host: u64) -> Result<()> {
    let guest = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    ensure!(
        guest.abs_diff(host) <= MARGIN,
        "the date: {guest} s since 1970, and the host's {host}"
    );
    ok("the date is the host's");
    Ok(())
}
