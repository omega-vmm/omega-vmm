//! The guest's initramfs, from the archives `--initramfs` gives.

use anyhow::{Context, Result};
use std::path::PathBuf;

/// The archives one after another, each from a 4-byte boundary as the
/// kernel's unpacker needs.
pub(crate) fn read(paths: &[PathBuf]) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    for path in paths {
        data.resize(data.len().next_multiple_of(4), 0);
        let file = std::fs::read(path).with_context(|| path.display().to_string())?;
        data.extend(file);
    }
    Ok(data)
}
