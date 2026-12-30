//! A client and an agent, with a socket between them that connects as a VM's
//! vsock does.

use guest_agent::frame::{self, Frame};
use guest_agent::{Agent, Call, PORT, Request, VERSION};
use guest_client::{Client, ClientError, Start, Status};
use std::fs;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

/// A directory with the socket of a guest; it goes when dropped.
struct Guest(PathBuf);

impl Guest {
    /// One that does `serve` with each connection to the agent's port.
    fn new<F>(serve: F) -> Self
    where
        F: Fn(UnixStream) + Clone + Send + 'static,
    {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("guest-client.{}.{n}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let guest = Self(dir);
        let listener = UnixListener::bind(guest.path("vsock")).unwrap();
        thread::spawn(move || {
            for mut stream in listener.incoming().map_while(Result::ok) {
                let serve = serve.clone();
                thread::spawn(move || {
                    let mut line = vec![0; format!("CONNECT {PORT}\n").len()];
                    if stream.read_exact(&mut line).is_ok() && stream.write_all(b"OK 1\n").is_ok() {
                        serve(stream);
                    }
                });
            }
        });
        guest
    }

    fn with_agent() -> (Self, Client) {
        let agent = Agent::default();
        let guest = Self::new(move |stream| drop(agent.serve(stream)));
        let client = guest.client();
        (guest, client)
    }

    fn client(&self) -> Client {
        let mut client = Client::new(&self.path("vsock"));
        client.set_timeout(Some(Duration::from_secs(20)));
        client
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Guest {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.0));
    }
}

fn sh(script: &str) -> Start {
    Start {
        command: ["sh", "-c", script].map(str::to_owned).into(),
        ..Start::default()
    }
}

fn refused<T: std::fmt::Debug>(result: Result<T, ClientError>) -> String {
    let e = result.unwrap_err();
    assert!(matches!(e, ClientError::Refused(_)), "{e:?}");
    e.to_string()
}

fn lost<T: std::fmt::Debug>(result: Result<T, ClientError>) -> String {
    let ClientError::Lost(e) = result.unwrap_err() else {
        panic!("the guest is not lost");
    };
    e.to_string()
}

#[test]
fn a_process_has_its_output_and_status() {
    let (guest, client) = Guest::with_agent();
    let out = client.run(sh("echo out; echo err >&2; exit 3")).unwrap();
    assert_eq!(out.status, Status::Exited(3));
    assert_eq!((&*out.stdout, &*out.stderr), (&b"out\n"[..], &b"err\n"[..]));

    let mut start = sh("pwd -P; echo $WHO");
    start.cwd = Some(guest.0.clone());
    start.env.insert("WHO".to_owned(), "me".to_owned());
    let cwd = guest.0.canonicalize().unwrap();
    let out = client.run(start).unwrap();
    let expected = format!("{}\nme\n", cwd.display());
    assert_eq!(String::from_utf8(out.stdout).unwrap(), expected);

    // More than a frame, and than a pipe holds.
    let out = client.run(sh("head -c 1000000 /dev/zero")).unwrap();
    assert!(out.stdout.len() == 1_000_000 && out.stdout.iter().all(|b| *b == 0));

    let mut none = sh("");
    none.command = vec!["/no/such/program".to_owned()];
    assert!(refused(client.run(none)).contains("/no/such/program: "));
    assert_eq!(refused(client.run(Start::default())), ": no program to run");
}

#[test]
fn a_process_outlives_who_started_it() {
    let (guest, client) = Guest::with_agent();
    let go = guest.path("go");
    let process = client
        .start(sh(&format!(
            "echo one; until [ -e {} ]; do sleep 0.01; done; echo two",
            go.display()
        )))
        .unwrap();
    // One connection has what there is, and ends.
    let mut out = Vec::new();
    while out.is_empty() {
        let status = client.peek(process, [0, 0], &mut out, &mut Vec::new());
        assert_eq!(status.unwrap(), Status::Running);
    }
    assert_eq!(out, b"one\n");
    fs::write(go, "").unwrap();
    // Another goes on from there, and a third has it all again.
    for (from, expected) in [(4, &b"two\n"[..]), (0, b"one\ntwo\n"), (99, b"")] {
        let mut out = Vec::new();
        let status = client.follow(process, [from, 0], &mut out, &mut Vec::new());
        assert_eq!(status.unwrap(), Status::Exited(0));
        assert_eq!(out, expected);
    }
}

#[test]
fn an_input_is_open_until_it_is_closed() {
    let (_guest, client) = Guest::with_agent();
    let mut start = sh("cat");
    start.stdin = true;
    let process = client.start(start).unwrap();
    let data = vec![b'x'; 300_000];
    let mut input = client.input(process).unwrap();
    input.write_all(&data).unwrap();
    // It waits its turn, and its end is not the process's.
    drop(input);
    let mut input = client.input(process).unwrap();
    input.write_all(b"end").unwrap();
    input.close().unwrap();
    let mut out = Vec::new();
    let status = client.follow(process, [0, 0], &mut out, &mut Vec::new());
    assert_eq!(status.unwrap(), Status::Exited(0));
    assert!(out == [&data, &b"end"[..]].concat(), "{} bytes", out.len());

    // Without one, a process reads nothing.
    assert_eq!(client.run(sh("cat")).unwrap().stdout, b"");
    let process = client.start(sh("sleep 60")).unwrap();
    let mut input = client.input(process).unwrap();
    drop(input.write_all(b"x"));
    assert!(refused(input.close()).contains("its input is closed"));
    client.signal(process, 9).unwrap();
}

#[test]
fn a_signal_and_a_timeout_end_all_a_process_started() {
    let (_guest, client) = Guest::with_agent();
    // The output is open until the last of them is gone.
    let script = "sleep 60 & sleep 60 & echo up; wait";
    let process = client.start(sh(script)).unwrap();
    let mut out = Vec::new();
    while out.is_empty() {
        client
            .peek(process, [0, 0], &mut out, &mut Vec::new())
            .unwrap();
    }
    client.signal(process, 15).unwrap();
    let status = client.follow(process, [0, 0], &mut Vec::new(), &mut Vec::new());
    assert_eq!(status.unwrap(), Status::Killed(15));
    assert_eq!(refused(client.signal(process, 15)), "it is done");
    assert_eq!(refused(client.signal(99, 15)), "no process 99");

    let mut start = sh(script);
    start.timeout_ms = Some(100);
    let began = Instant::now();
    assert_eq!(client.run(start).unwrap().status, Status::Killed(9));
    assert!(began.elapsed() < Duration::from_secs(10));
}

#[test]
fn an_attached_process_ends_with_who_follows_it() {
    let (_guest, mut client) = Guest::with_agent();
    let start = |attached| Start {
        attached,
        ..sh("sleep 60 & echo up; wait")
    };
    let (attached, other) = (start(true), start(false));
    let attached = client.start(attached).unwrap();
    let other = client.start(other).unwrap();
    let peek = |client: &Client, process| {
        let mut out = Vec::new();
        let status = client.peek(process, [0, 0], &mut out, &mut Vec::new());
        (status.unwrap(), out)
    };
    // One that only looks may go.
    while peek(&client, attached).1.is_empty() {}
    assert_eq!(peek(&client, attached).0, Status::Running);

    client.set_timeout(Some(Duration::from_millis(100)));
    for process in [attached, other] {
        let cut = client.follow(process, [0, 0], &mut Vec::new(), &mut Vec::new());
        assert_eq!(lost(cut), "no answer in time");
    }
    client.set_timeout(Some(Duration::from_secs(20)));
    let began = Instant::now();
    while peek(&client, attached).0 == Status::Running {
        assert!(began.elapsed() < Duration::from_secs(10));
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(peek(&client, attached).0, Status::Killed(9));
    thread::sleep(Duration::from_secs(2));
    assert_eq!(peek(&client, other).0, Status::Running);
    client.signal(other, 9).unwrap();
}

#[test]
fn the_output_of_the_last_processes_is_kept() {
    let (_guest, client) = Guest::with_agent();
    let first = client.start(sh("echo 1")).unwrap();
    let running = client.start(sh("sleep 60")).unwrap();
    let long = client.start(sh("sleep 60")).unwrap();
    for _ in 0..70 {
        client.run(sh(":")).unwrap();
    }
    let gone = client.follow(first, [0, 0], &mut Vec::new(), &mut Vec::new());
    assert_eq!(refused(gone), format!("no process {first}"));
    // The last to be done, not to be started.
    client.signal(long, 9).unwrap();
    let follow = |id| client.follow(id, [0, 0], &mut Vec::new(), &mut Vec::new());
    follow(long).unwrap();
    client.run(sh(":")).unwrap();
    follow(long).unwrap();
    // But no process is forgotten before it is done.
    client.signal(running, 9).unwrap();
}

#[test]
fn files_are_read_and_written() {
    let (guest, client) = Guest::with_agent();
    let path = guest.path("file");
    let data: Vec<u8> = (0..200_000_u32).map(|n| (n % 251) as u8).collect();
    client.write(&path, Some(0o750), &data).unwrap();
    let read = client.read(&path).unwrap();
    assert!(read == data, "{} bytes, or others", read.len());
    let mode = fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o750);
    client.write(&path, None, b"short").unwrap();
    assert_eq!(client.read(&path).unwrap(), b"short");
    client.write(&path, None, b"").unwrap();
    assert_eq!(client.read(&path).unwrap(), b"");

    std::os::unix::fs::symlink("file", guest.path("link")).unwrap();
    assert_eq!(client.list(&guest.0).unwrap(), ["file", "link", "vsock"]);
    let resolved = client.resolve(&guest.path("link")).unwrap();
    assert_eq!(resolved, path.canonicalize().unwrap());

    let none = guest.path("none/file");
    for why in [
        refused(client.read(&none)),
        refused(client.write(&none, None, &data)),
        refused(client.list(&none)),
        refused(client.resolve(&none)),
    ] {
        assert!(why.starts_with(&none.display().to_string()), "{why}");
    }
}

/// From the first, whether the file is new or there already.
#[test]
fn a_file_has_its_mode_before_its_data() {
    let agent = Agent::default();
    let guest = Guest::new(move |stream| drop(agent.serve(stream)));
    let old = guest.path("old");
    fs::write(&old, "was").unwrap();
    for path in [guest.path("new"), old] {
        let mut stream = UnixStream::connect(guest.path("vsock")).unwrap();
        writeln!(stream, "CONNECT {PORT}").unwrap();
        stream.read_exact(&mut [0; 5]).unwrap();
        let request = Request::Write {
            path: path.clone(),
            mode: Some(0o600),
        };
        let call = Call {
            version: VERSION,
            request,
        };
        frame::write_message(&mut stream, &call).unwrap();
        frame::write_data(&mut stream, b"secret").unwrap();
        // Not yet all of it.
        let began = Instant::now();
        while fs::read(&path).unwrap_or_default() != b"secret" {
            assert!(began.elapsed() < Duration::from_secs(20));
            thread::sleep(Duration::from_millis(1));
        }
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "{}", path.display());
    }
}

#[test]
fn a_port_is_forwarded() {
    let (_guest, client) = Guest::with_agent();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let server = thread::spawn(move || {
        let (mut tcp, _) = listener.accept().unwrap();
        let mut asked = Vec::new();
        tcp.read_to_end(&mut asked).unwrap();
        tcp.write_all(&asked).unwrap();
    });
    let mut stream = client.forward(&addr).unwrap();
    stream.write_all(b"hello").unwrap();
    stream.shutdown(Shutdown::Write).unwrap();
    let mut back = Vec::new();
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    stream.read_to_end(&mut back).unwrap();
    assert_eq!(back, b"hello");
    server.join().unwrap();
    assert!(refused(client.forward("127.0.0.1:1")).starts_with("127.0.0.1:1: "));
}

#[test]
fn another_version_is_refused() {
    let (guest, _) = Guest::with_agent();
    let mut stream = UnixStream::connect(guest.path("vsock")).unwrap();
    writeln!(stream, "CONNECT {PORT}").unwrap();
    stream.read_exact(&mut [0; 5]).unwrap();
    let call = serde_json::json!({"version": 99, "request": {"Teleport": 1}});
    frame::write_message(&mut stream, &call).unwrap();
    let Frame::Message(answer) = Frame::read(&mut stream).unwrap() else {
        panic!("not an answer");
    };
    let answer = String::from_utf8(answer).unwrap();
    assert!(
        answer.contains("version 2, and its client of 99"),
        "{answer}"
    );
}

#[test]
fn a_guest_is_not_trusted() {
    let of = |answer: &'static [u8]| {
        let guest = Guest::new(move |mut stream| {
            drop(Frame::read(&mut stream));
            drop(stream.write_all(answer));
            // Without an end, for the client to give up by itself.
            thread::sleep(Duration::from_secs(5));
        });
        let mut client = guest.client();
        client.set_timeout(Some(Duration::from_millis(300)));
        let began = Instant::now();
        let why = lost(client.read("/file".as_ref()));
        assert!(began.elapsed() < Duration::from_secs(4), "{why}");
        why
    };
    assert_eq!(of(b""), "no answer in time");
    assert_eq!(of(&[1, 0, 0, 0, 9, 1]), "no answer in time");
    assert_eq!(
        of(&[1, 0xff, 0xff, 0xff, 0xff]),
        "a frame of 4294967295 bytes"
    );
    assert_eq!(of(&[7, 0, 0, 0, 0]), "a frame of kind 7");
    assert!(of(b"\0\0\0\0\x02{}").contains("expected"));
    assert!(of(b"\0\0\0\0\x13{\"Ok\":{\"Names\":[]}}").contains("another request"));

    // An answer that comes, but never all of it.
    let slow = Guest::new(|mut stream| {
        drop(Frame::read(&mut stream));
        while frame::write_data(&mut stream, b"x").is_ok() {
            thread::sleep(Duration::from_millis(5));
        }
    });
    let mut client = slow.client();
    client.set_timeout(Some(Duration::from_millis(300)));
    let began = Instant::now();
    assert_eq!(lost(client.read("/file".as_ref())), "no answer in time");
    assert!(began.elapsed() < Duration::from_secs(2));

    // It does not end a file, or what a process wrote.
    let endless = Guest::new(|mut stream| {
        drop(Frame::read(&mut stream));
        while frame::write_data(&mut stream, &vec![0; 64 << 10]).is_ok() {}
    });
    let read = endless.client().read("/file".as_ref());
    assert!(matches!(read, Err(ClientError::TooLong(_))));

    // There is no guest.
    let vsock = endless.path("none");
    lost(Client::new(&vsock).boot_id());
}
