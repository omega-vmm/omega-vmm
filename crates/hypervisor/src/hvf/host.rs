//! What macOS says of itself, and lets the VMM have.

use anyhow::{Context, Result};
use log::warn;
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

/// The bytes in a page.
pub(super) fn page_size() -> Result<u64> {
    let mut size = [0; 8];
    sysctl(c"hw.pagesize", &mut size)?;
    Ok(u64::from_le_bytes(size))
}

/// Allows as many descriptors as macOS lets us have: it starts programs with
/// 256, and each device queue has several.
pub(super) fn raise_descriptor_limit() -> Result<()> {
    // More than this fails, whatever the hard limit.
    let mut most = [0; 8];
    sysctl(c"kern.maxfilesperproc", &mut most)?;
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: it writes the limit.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) } != 0 {
        return Err(io::Error::last_os_error()).context("the limit of open files");
    }
    let most = limit.rlim_max.min(u64::from_le_bytes(most));
    if limit.rlim_cur < most {
        limit.rlim_cur = most;
        // SAFETY: it reads the limit.
        if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raw const limit) } != 0 {
            let e = io::Error::last_os_error();
            warn!("raising the limit of open files: {e}");
        }
    }
    Ok(())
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
        assert_eq!(page_size().unwrap(), 16 << 10);
        raise_descriptor_limit().unwrap();
        // More than a shell gives.
        let files: Vec<_> = (0..1000)
            .map(|_| std::fs::File::open("/dev/null"))
            .collect::<Result<_, _>>()
            .unwrap();
        drop(files);
    }
}
