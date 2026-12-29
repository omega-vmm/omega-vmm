//! What a connection carries: frames.
//!
//! Each is a byte that says of what, its length in 4 bytes, big-endian, and
//! so many bytes. A frame longer than its kind may be is an error before any
//! of it is read, as neither side has to trust the other.

use serde::Serialize;
use std::io::{self, ErrorKind, Read, Write};

/// The longest message.
pub const MESSAGE_MAX: usize = 1 << 20;
/// The most data in a frame.
pub const DATA_MAX: usize = 64 << 10;

const MESSAGE: u8 = 0;
const DATA: u8 = 1;
const STDERR: u8 = 2;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Frame {
    /// JSON.
    Message(Vec<u8>),
    /// Of a file, a process's input or its standard output.
    Data(Vec<u8>),
    /// Of a process's standard error.
    Stderr(Vec<u8>),
}

impl Frame {
    pub fn read<R: Read>(from: &mut R) -> io::Result<Self> {
        let mut header = [0; 5];
        from.read_exact(&mut header)?;
        let [kind, len @ ..] = header;
        let len = u32::from_be_bytes(len) as usize;
        let (of, max): (fn(Vec<u8>) -> Self, _) = match kind {
            MESSAGE => (Self::Message, MESSAGE_MAX),
            DATA => (Self::Data, DATA_MAX),
            STDERR => (Self::Stderr, DATA_MAX),
            _ => return Err(invalid(format!("a frame of kind {kind}"))),
        };
        if len > max {
            return Err(invalid(format!("a frame of {len} bytes")));
        }
        let mut data = vec![0; len];
        from.read_exact(&mut data)?;
        Ok(of(data))
    }
}

pub fn write_message<W: Write, T: Serialize>(to: &mut W, message: &T) -> io::Result<()> {
    let message = serde_json::to_vec(message)?;
    if message.len() > MESSAGE_MAX {
        return Err(invalid(format!("a message of {} bytes", message.len())));
    }
    write(to, MESSAGE, &message)
}

/// Writes `data`, of at most `DATA_MAX` bytes.
pub fn write_data<W: Write>(to: &mut W, data: &[u8]) -> io::Result<()> {
    write(to, DATA, data)
}

/// As `write_data`, of a process's standard error.
pub fn write_stderr<W: Write>(to: &mut W, data: &[u8]) -> io::Result<()> {
    write(to, STDERR, data)
}

fn write<W: Write>(to: &mut W, kind: u8, data: &[u8]) -> io::Result<()> {
    // In one write, for one packet.
    let mut frame = vec![kind];
    frame.extend((data.len() as u32).to_be_bytes());
    frame.extend(data);
    to.write_all(&frame)
}

fn invalid(why: String) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, why)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_read_as_written() {
        let mut bytes = Vec::new();
        write_message(&mut bytes, &"hello").unwrap();
        write_data(&mut bytes, &vec![7; DATA_MAX]).unwrap();
        write_stderr(&mut bytes, b"").unwrap();
        let mut from = &*bytes;
        let mut next = || Frame::read(&mut from);
        assert_eq!(next().unwrap(), Frame::Message(b"\"hello\"".to_vec()));
        assert_eq!(next().unwrap(), Frame::Data(vec![7; DATA_MAX]));
        assert_eq!(next().unwrap(), Frame::Stderr(Vec::new()));
        assert_eq!(next().unwrap_err().kind(), ErrorKind::UnexpectedEof);
    }

    #[test]
    fn a_frame_too_long_is_refused_unread() {
        for (kind, max) in [(MESSAGE, MESSAGE_MAX), (DATA, DATA_MAX), (STDERR, DATA_MAX)] {
            for len in [max as u32 + 1, u32::MAX] {
                let mut header = vec![kind];
                header.extend(len.to_be_bytes());
                let refused = Frame::read(&mut &*header).unwrap_err();
                assert_eq!(refused.kind(), ErrorKind::InvalidData);
            }
        }
        let refused = Frame::read(&mut &[9, 0, 0, 0, 0][..]).unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::InvalidData);
    }
}
