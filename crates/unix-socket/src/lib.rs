//! Unix sockets that a server binds to a path, which one that was killed
//! leaves behind.

#![deny(missing_docs)]

use std::io;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::UnixStream;
use std::path::Path;

/// Removes the socket at `path`, if there is one, so that it can be bound.
/// Fails if a server still listens on it, or if something other than a
/// socket is at `path`.
pub fn remove_stale(path: &Path) -> io::Result<()> {
    let fail = |kind, why| Err(io::Error::new(kind, format!("{} {why}", path.display())));
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() => match UnixStream::connect(path) {
            Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => std::fs::remove_file(path),
            // Such as that the server is another user's.
            Err(e) => Err(io::Error::new(
                e.kind(),
                format!("{} may be in use: {e}", path.display()),
            )),
            Ok(_) => fail(io::ErrorKind::AddrInUse, "is in use"),
        },
        Ok(_) => fail(io::ErrorKind::AlreadyExists, "exists and is not a socket"),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[test]
    fn only_a_socket_that_no_server_has_is_removed() {
        let path = std::env::temp_dir().join(format!("unix-socket-{}", std::process::id()));
        let server = UnixListener::bind(&path).unwrap();
        let refused = remove_stale(&path).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::AddrInUse);
        UnixStream::connect(&path).unwrap();
        drop(server);
        remove_stale(&path).unwrap();
        assert!(!path.exists());
        remove_stale(&path).unwrap();
        std::fs::write(&path, "kept").unwrap();
        let refused = remove_stale(&path).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "kept");
        std::fs::remove_file(&path).unwrap();
    }
}
