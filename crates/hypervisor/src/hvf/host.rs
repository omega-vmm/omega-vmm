//! What macOS says of itself, and lets the VMM have.

use anyhow::{Context, Result};
use std::ffi::CStr;
use std::io;
use std::ptr;

/// macOS's major version.
pub(super) fn version() -> Result<u32> {
    let mut version = [0; 32];
    sysctl(c"kern.osproductversion", &mut version)?;
    let version = CStr::from_bytes_until_nul(&version)?.to_str()?;
    let major = version.split('.').next().unwrap_or_default();
    major.parse().with_context(|| version.to_owned())
}

/// The most descriptors a process can have, whatever its hard limit.
pub(super) fn descriptors_max() -> Result<u64> {
    let mut most = [0; 8];
    sysctl(c"kern.maxfilesperproc", &mut most)?;
    Ok(u64::from_le_bytes(most))
}

/// Reads `name` into the start of `value`, whose rest stays zero.
fn sysctl(name: &CStr, value: &mut [u8]) -> Result<()> {
    let mut len = value.len();
    // SAFETY: it writes up to `len` bytes of the value, and changes nothing.
    let got = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            value.as_mut_ptr().cast(),
            &raw mut len,
            ptr::null_mut(),
            0,
        )
    };
    if got != 0 {
        return Err(io::Error::last_os_error()).with_context(|| format!("{name:?}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_this_mac_says() {
        assert!(version().unwrap() >= 11);
        assert!(descriptors_max().unwrap() > 1000);
    }
}
