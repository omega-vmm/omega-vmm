//! The guest's initramfs, from the archives `--initramfs` gives.

use crate::{MachineError, Result};
use std::fs::File;
use std::path::{Path, PathBuf};
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

/// The archives one after another, each from a 4-byte boundary as the
/// kernel's unpacker needs.
#[derive(Debug)]
pub(crate) struct Initramfs<'a> {
    /// Each with where it starts.
    archives: Vec<(u64, &'a Path, Archive)>,
    pub len: u64,
}

#[derive(Debug)]
enum Archive {
    /// Of so many bytes, to go to the guest's memory without a copy between.
    File(File, usize),
    /// What is not a file, such as a pipe, does not say how long it is.
    Read(Vec<u8>),
}

impl<'a> Initramfs<'a> {
    pub(crate) fn open(paths: &'a [PathBuf]) -> Result<Self> {
        let (mut archives, mut end) = (Vec::new(), 0_u64);
        for path in paths {
            let open = || {
                let file = File::open(path)?;
                let metadata = file.metadata()?;
                Ok::<_, std::io::Error>(if metadata.is_file() {
                    (Archive::File(file, metadata.len() as usize), metadata.len())
                } else {
                    let data = std::fs::read(path)?;
                    let len = data.len() as u64;
                    (Archive::Read(data), len)
                })
            };
            let (archive, len) = open().map_err(|e| MachineError::File(path.clone(), e))?;
            let start = end.next_multiple_of(4);
            archives.push((start, path.as_path(), archive));
            end = start + len;
        }
        Ok(Self { archives, len: end })
    }

    /// Writes them at `at`, and zeros between them.
    pub(crate) fn load(self, mem: &GuestMemoryMmap, at: u64) -> Result<()> {
        let mut end = 0;
        for (start, path, archive) in self.archives {
            mem.write_slice(&[0; 4][..(start - end) as usize], GuestAddress(at + end))?;
            let to = GuestAddress(at + start);
            let (loaded, len) = match archive {
                Archive::File(mut file, len) => {
                    (mem.read_exact_volatile_from(to, &mut file, len), len)
                }
                Archive::Read(data) => (mem.write_slice(&data, to), data.len()),
            };
            loaded.map_err(|e| MachineError::Initramfs(path.into(), e))?;
            end = start + len as u64;
        }
        Ok(())
    }
}
