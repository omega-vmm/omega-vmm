//! virtio-fs: a directory of the host's, which a vhost-user backend such as
//! virtiofsd serves.

use crate::{VhostUser, VhostUserConfig};
use std::io;
use std::num::NonZeroU8;
use std::path::Path;
use virtio_bindings::virtio_ids::VIRTIO_ID_FS;
use vm_memory::GuestMemoryMmap;

#[cfg(test)]
mod tests;

const QUEUE_SIZE: u16 = 256;
/// The bytes the configuration has for the tag, with zeros after it.
const TAG: usize = 36;

impl VhostUser {
    /// A file system that the guest mounts as `tag`, served by the backend
    /// that listens on `socket`, with `queues` for requests and one for
    /// those that overtake them, in a guest with `ram`, which must be
    /// shared.
    pub fn fs(
        socket: &Path,
        tag: &str,
        queues: NonZeroU8,
        ram: &GuestMemoryMmap,
    ) -> io::Result<Self> {
        if tag.is_empty() || tag.len() > TAG {
            let e = format!("tag {tag:?} is not of 1 to {TAG} bytes");
            return Err(io::Error::new(io::ErrorKind::InvalidInput, e));
        }
        // 5.11.4: the tag and the number of request queues.
        let mut space = tag.as_bytes().to_vec();
        space.resize(TAG, 0);
        space.extend(u32::from(queues.get()).to_le_bytes());
        let config = VhostUserConfig {
            name: format!("fs {tag}"),
            device_type: VIRTIO_ID_FS,
            // Mass storage, of no kind that PCI defines.
            class_code: 0x01_8000,
            features: 0,
            queue_sizes: vec![QUEUE_SIZE; 1 + usize::from(queues.get())],
            space,
        };
        Self::connect(socket, config, ram)
    }
}
