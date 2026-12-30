//! How many descriptors the VMM can have open.

use anyhow::{Context, Result};
use log::warn;
use std::io;

/// Allows as many as the hard limit does, up to `most`. The soft limit that
/// programs start with, often 1024 on Linux and 256 on macOS, is for those
/// that use `select`; each device queue here has several descriptors, and
/// each interrupt of a passed-through device has one.
pub(crate) fn raise(most: u64) -> Result<()> {
    let mut limit = get()?;
    let most = limit.rlim_max.min(most);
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

fn get() -> Result<libc::rlimit> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: it writes the limit.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) } != 0 {
        return Err(io::Error::last_os_error()).context("the limit of open files");
    }
    Ok(limit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_soft_limit_goes_up_to_the_hard_one_and_never_down() {
        let most = get().unwrap().rlim_max.min(2000);
        let low = libc::rlimit {
            rlim_cur: 500,
            ..get().unwrap()
        };
        // SAFETY: it reads the limit.
        let set = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raw const low) };
        assert_eq!(set, 0);
        raise(most).unwrap();
        assert_eq!(get().unwrap().rlim_cur, most);
        raise(most - 1).unwrap();
        assert_eq!(get().unwrap().rlim_cur, most);
    }
}
