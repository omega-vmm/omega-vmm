//! The kernels arm64 Linux builds: an Image, `Image.gz`, and the EFI
//! program `vmlinuz.efi` that has an `Image.gz` in it.

use crate::KernelError;
use flate2::read::GzDecoder;
use std::borrow::Cow;
use std::io::Read;

type Result<T> = std::result::Result<T, KernelError>;

const GZIP: &[u8] = &[0x1f, 0x8b];
/// The Image header's length, and the offsets of its fields.
pub(super) const HEADER: usize = 64;
const TEXT_OFFSET: usize = 8;
const IMAGE_SIZE: usize = 16;
const FLAGS: usize = 24;
const MAGIC: usize = 56;
const BIG_ENDIAN: u64 = 1 << 0;
/// `vmlinuz.efi` starts "MZ", with "zimg" here; then come the offset and
/// size of its payload, and the name of what compressed it.
const ZIMG: usize = 4;
const PAYLOAD_OFFSET: usize = 8;
const PAYLOAD_SIZE: usize = 12;
const COMPRESSION: usize = 24;

/// A kernel as Linux's arm64 boot protocol has it.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Image<'a> {
    pub data: Cow<'a, [u8]>,
    /// Where it goes, from a 2 MiB boundary.
    pub offset: u64,
    /// What it takes there: more than its data, for its BSS.
    pub size: u64,
}

impl<'a> Image<'a> {
    /// Whether a file that starts with `start` has its Image in it as it is.
    pub(super) fn is_plain(start: &[u8]) -> bool {
        start
            .get(MAGIC..)
            .is_some_and(|m| m.starts_with(b"ARM\x64"))
            && !start.starts_with(GZIP)
            && start.get(ZIMG..ZIMG + 4) != Some(b"zimg")
    }

    /// The kernel in `file`, of at most `limit` bytes.
    pub(super) fn parse(file: &'a [u8], limit: u64) -> Result<Self> {
        let data = if file.starts_with(GZIP) {
            Cow::Owned(gunzip(file, limit)?)
        } else if file.starts_with(b"MZ")
            && file.get(ZIMG..).is_some_and(|f| f.starts_with(b"zimg"))
        {
            Cow::Owned(gunzip(payload(file)?, limit)?)
        } else {
            Cow::Borrowed(file)
        };
        let (offset, size) = place(&data, data.len() as u64, limit)?;
        Ok(Self { data, offset, size })
    }
}

/// Where an Image of `len` bytes goes, from its header, and what it takes
/// there: `offset` and `size` of [`Image`].
pub(super) fn place(data: &[u8], len: u64, limit: u64) -> Result<(u64, u64)> {
    if data.len() < HEADER || !data[MAGIC..].starts_with(b"ARM\x64") {
        return Err(KernelError::NotImage);
    }
    let field = |at: usize| u64::from_le_bytes(data[at..at + 8].try_into().unwrap());
    let (offset, size) = (field(TEXT_OFFSET), field(IMAGE_SIZE));
    if field(FLAGS) & BIG_ENDIAN != 0 {
        return Err(KernelError::BigEndian);
    }
    if size == 0 {
        return Err(KernelError::TooOld);
    }
    if offset >= 2 << 20 {
        return Err(KernelError::TextOffset(offset));
    }
    let size = size.max(len);
    if size > limit {
        return Err(KernelError::TooBig(size));
    }
    Ok((offset, size))
}

/// The compressed Image in a `vmlinuz.efi`.
fn payload(file: &[u8]) -> Result<&[u8]> {
    let field = |at: usize| -> Option<usize> {
        let bytes = file.get(at..at + 4)?.try_into().ok()?;
        usize::try_from(u32::from_le_bytes(bytes)).ok()
    };
    let name = file.get(COMPRESSION..COMPRESSION + 32).unwrap_or_default();
    let name = name.split(|b| *b == 0).next().unwrap_or_default();
    if name != b"gzip" {
        return Err(KernelError::Compression(
            String::from_utf8_lossy(name).into(),
        ));
    }
    let payload = || {
        let start = field(PAYLOAD_OFFSET)?;
        file.get(start..start.checked_add(field(PAYLOAD_SIZE)?)?)
    };
    payload().ok_or(KernelError::Truncated)
}

fn gunzip(file: &[u8], limit: u64) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    (GzDecoder::new(file).take(limit.saturating_add(1)))
        .read_to_end(&mut data)
        .map_err(KernelError::Decompress)?;
    if data.len() as u64 > limit {
        return Err(KernelError::DecompressedTooBig);
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::io::Write;

    const LIMIT: u64 = 1 << 20;

    fn image(offset: u64, size: u64, flags: u64) -> Vec<u8> {
        let mut data = vec![0; 100];
        for (at, field) in [(TEXT_OFFSET, offset), (IMAGE_SIZE, size), (FLAGS, flags)] {
            data[at..at + 8].copy_from_slice(&field.to_le_bytes());
        }
        data[MAGIC..MAGIC + 4].copy_from_slice(b"ARM\x64");
        data
    }

    fn gzip(data: &[u8]) -> Vec<u8> {
        let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
        gz.write_all(data).unwrap();
        gz.finish().unwrap()
    }

    fn zboot(payload: &[u8], offset: u32, size: u32, compression: &[u8]) -> Vec<u8> {
        let mut data = b"MZ\0\0zimg".to_vec();
        data.extend(offset.to_le_bytes());
        data.extend(size.to_le_bytes());
        data.resize(COMPRESSION, 0);
        data.extend(compression);
        data.resize(64, 0);
        data.extend(payload);
        data
    }

    fn error(file: &[u8]) -> String {
        Image::parse(file, LIMIT).unwrap_err().to_string()
    }

    #[test]
    fn each_kind_of_kernel() {
        let plain = image(0x8_0000, 0x2000, 0xa);
        let gz = gzip(&plain);
        let efi = zboot(&gz, 64, gz.len() as u32, b"gzip\0");
        for file in [&plain, &gz, &efi] {
            let parsed = Image::parse(file, LIMIT).unwrap();
            assert_eq!(*parsed.data, *plain);
            assert_eq!((parsed.offset, parsed.size), (0x8_0000, 0x2000));
        }
        // Its data can go past what the header says.
        assert_eq!(Image::parse(&image(0, 1, 0), LIMIT).unwrap().size, 100);
    }

    #[test]
    fn what_is_no_kernel() {
        assert!(error(b"").contains("not an arm64 Image"));
        assert!(error(&image(0, 0x1000, 0)[..63]).contains("not an arm64 Image"));
        assert!(error(b"MZ").contains("not an arm64 Image"));
        assert!(error(&[0x1f, 0x8b, 8, 0]).contains("decompressing"));
        assert!(error(&image(0, 0, 0)).contains("3.17"));
        assert!(error(&image(0, 0x1000, 1)).contains("big-endian"));
        assert!(error(&image(!0, 0x1000, 0)).contains("text offset"));
        assert!(error(&image(0, !0, 0)).contains("do not fit"));
        assert!(error(&gzip(&vec![0; LIMIT as usize + 1])).contains("does not fit"));
    }

    #[test]
    fn a_payload_is_within_its_file() {
        assert!(error(b"MZ\0\0zimg").contains("only gzip"));
        assert!(error(&zboot(&[], 64, 0, b"zstd\0")).contains("by zstd"));
        for (offset, size) in [(64, 1), (65, 0), (!0, !0)] {
            assert!(error(&zboot(&[], offset, size, b"gzip\0")).contains("truncated"));
        }
    }
}
