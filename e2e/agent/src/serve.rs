//! The guest's side of the connection.

use anyhow::{Context, Result, ensure};
use e2e_agent::{PORT, Reply, Request};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::process::Command;

pub(crate) fn run() -> Result<()> {
    let host = connect().context("connecting to the host")?;
    for line in BufReader::new(&host).lines() {
        let reply = match serde_json::from_str(&line?) {
            Ok(request) => answer(&request).map_err(|e| format!("{e:#}")),
            Err(e) => Err(format!("{e}: is the guest image older than the test?")),
        };
        writeln!(&host, "{}", serde_json::to_string::<Reply>(&reply)?)?;
    }
    Ok(())
}

fn answer(request: &Request) -> Result<String> {
    match request {
        Request::Read(path) => fs::read_to_string(path).with_context(|| path.display().to_string()),
        Request::Write(path, text) => {
            fs::write(path, text).with_context(|| path.display().to_string())?;
            Ok(String::new())
        }
        Request::List(path) => {
            let at = || path.display().to_string();
            let mut names = Vec::new();
            for entry in fs::read_dir(path).with_context(at)? {
                let name = entry.with_context(at)?.file_name();
                names.push(name.to_string_lossy().into_owned());
            }
            names.sort();
            Ok(names.join("\n"))
        }
        Request::Resolve(path) => {
            let path = fs::canonicalize(path).with_context(|| path.display().to_string())?;
            Ok(path.display().to_string())
        }
        Request::Exec(command) => {
            let (program, args) = command.split_first().context("no program to run")?;
            let out =
                (Command::new(program).args(args).output()).with_context(|| program.to_owned())?;
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            ensure!(
                out.status.success(),
                "{}: {}\n{stdout}{stderr}",
                command.join(" "),
                out.status
            );
            Ok(stdout.into_owned())
        }
    }
}

fn connect() -> io::Result<File> {
    // SAFETY: socket takes no pointers and returns a new descriptor or -1.
    let fd = unsafe { libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the descriptor is new and ours.
    let socket = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: sockaddr_vm is plain data, valid zeroed.
    let mut host: libc::sockaddr_vm = unsafe { std::mem::zeroed() };
    host.svm_family = libc::AF_VSOCK as libc::sa_family_t;
    host.svm_cid = libc::VMADDR_CID_HOST;
    host.svm_port = PORT;
    let len = size_of::<libc::sockaddr_vm>() as libc::socklen_t;
    // SAFETY: connect reads the address, of `len` bytes.
    if unsafe { libc::connect(socket.as_raw_fd(), (&raw const host).cast(), len) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(File::from(socket))
}
