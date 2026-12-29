use std::path::{Path, PathBuf};

/// The Linux that a guest boots, each time as its files then are.
#[derive(Clone, Copy, Debug)]
pub struct Linux<'a> {
    pub kernel: &'a Path,
    /// Archives the kernel unpacks in turn, later files replacing earlier.
    pub initramfs: &'a [PathBuf],
    pub cmdline: &'a str,
}
