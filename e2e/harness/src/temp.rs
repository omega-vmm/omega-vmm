//! Files on the host, thrown away after.

use anyhow::{Context, Result};
use std::env;
use std::fmt;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A directory, its path short enough for sockets.
#[derive(Debug)]
pub(crate) struct TempDir(pub(crate) PathBuf);

impl TempDir {
    pub(crate) fn new() -> Result<Self> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!("omega-e2e.{}.{n}", std::process::id()));
        fs::create_dir_all(&dir).with_context(|| dir.display().to_string())?;
        Ok(Self(dir))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.0));
    }
}

/// A file, such as a disk's; it prints as its path. Make it before the `Vm`
/// that uses it, to outlive it.
#[derive(Debug)]
pub struct TempFile(TempDir);

impl TempFile {
    /// Of `data`, then zeros up to `len` bytes.
    pub fn new(data: &[u8], len: u64) -> Result<Self> {
        let file = Self(TempDir::new()?);
        let path = file.path();
        fs::write(&path, data)?;
        fs::OpenOptions::new()
            .write(true)
            .open(path)?
            .set_len(len)?;
        Ok(file)
    }

    fn path(&self) -> PathBuf {
        self.0.0.join("file")
    }
}

impl fmt::Display for TempFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.path().display().fmt(f)
    }
}
