//! How fast the VMM's virtio devices are: virtio-blk, virtio-net against
//! the host end of its tap, and virtio-vsock. Each result is a check that
//! passed, NAME = VALUE UNIT, higher being better.

use crate::check::ok;
use crate::sys;
use crate::vsock::{HOST_CID, connect};
use anyhow::{Context, Result, ensure};
use e2e_protocol::{bench, echo};
use io_uring::{IoUring, opcode, types};
use std::fmt;
use std::fs::OpenOptions;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::TcpStream;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::thread;
use std::time::{Duration, Instant};

const TIME: Duration = Duration::from_secs(2);
/// Not measured: the guest and the host settle first.
const WARM_UP: Duration = Duration::from_millis(500);

/// The disk alone, for one behind an IOMMU.
pub fn disk() -> Result<()> {
    let small = |write, depth, jobs| Load {
        write,
        len: 4 << 10,
        depth,
        jobs,
    };
    small(false, 1, 1).run()?;
    small(true, 1, 1).run()?;
    small(false, 32, 1).run()?;
    small(false, 32, 4).run()?;
    let large = Load {
        write: false,
        len: 128 << 10,
        depth: 16,
        jobs: 1,
    };
    large.run()
}

/// Every device, but virtio-net only with `net`.
pub fn run(net: bool) -> Result<()> {
    disk()?;
    if net {
        tcp()?;
    }
    streams("vsock", || connect(HOST_CID, bench::PORT.into()))
}

fn tcp() -> Result<()> {
    sys::run("ip", &["link", "set", "eth0", "up"])?;
    let addr = format!("{}/24", echo::GUEST);
    sys::run("ip", &["addr", "add", &addr, "dev", "eth0"])?;
    let tcp = || {
        let stream = TcpStream::connect((*echo::ADDR.ip(), bench::PORT))?;
        stream.set_nodelay(true)?;
        Ok(stream)
    };
    // The first packets wait for the bridge to forward.
    let deadline = Instant::now() + Duration::from_secs(10);
    while let Err(e) = tcp() {
        ensure!(Instant::now() < deadline, "the host's port: {e}");
    }
    streams("tcp", tcp)
}

/// Random requests of `len` bytes to /dev/vda, past the page cache, `depth`
/// at a time from each of `jobs` threads.
#[derive(Clone, Copy, Debug)]
struct Load {
    write: bool,
    len: u32,
    depth: u32,
    jobs: u32,
}

impl fmt::Display for Load {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = if self.write { "write" } else { "read" };
        let kib = self.len >> 10;
        write!(f, "disk-{kind}-{kib}k-{}x{}", self.jobs, self.depth)
    }
}

impl Load {
    fn run(self) -> Result<()> {
        let done = each(self.jobs, |job| self.job(job))?;
        ok(format_args!("{self} = {done:.0} requests/s"));
        Ok(())
    }

    fn job(self, job: u32) -> Result<f64> {
        let mut disk = OpenOptions::new()
            .read(true)
            .write(self.write)
            .custom_flags(libc::O_DIRECT)
            .open("/dev/vda")
            .context("/dev/vda")?;
        let blocks = disk.seek(SeekFrom::End(0))? / u64::from(self.len);
        let mut ring = IoUring::new(self.depth)?;
        // Each request's buffer, a multiple of the page it is aligned to.
        let mut memory = vec![0_u8; self.len as usize * self.depth as usize + 4096];
        let start = memory.as_ptr().align_offset(4096);
        let buffers = memory[start..].as_mut_ptr();
        let mut random = 0x9e37_79b9_7f4a_7c15 ^ u64::from(job);
        let mut submit = |ring: &mut IoUring, n: u64| -> Result<()> {
            // xorshift64.
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            let at = random % blocks * u64::from(self.len);
            let fd = types::Fd(disk.as_raw_fd());
            let buffer = buffers.wrapping_add(n as usize * self.len as usize);
            let entry = if self.write {
                opcode::Write::new(fd, buffer, self.len).offset(at).build()
            } else {
                opcode::Read::new(fd, buffer, self.len).offset(at).build()
            };
            // SAFETY: the buffer is the request's own, and `memory` is kept
            // until every request is done.
            unsafe { ring.submission().push(&entry.user_data(n)) }?;
            Ok(())
        };
        for n in 0..self.depth {
            submit(&mut ring, n.into())?;
        }
        let mut in_flight = self.depth;
        let mut clock = Clock::start();
        while in_flight > 0 {
            ring.submit_and_wait(1)?;
            let done: Vec<_> = (ring.completion())
                .map(|c| (c.user_data(), c.result()))
                .collect();
            let more = clock.count(done.len() as u64);
            for (n, result) in done {
                ensure!(
                    u32::try_from(result) == Ok(self.len),
                    "{self}: request gave {result}"
                );
                if more {
                    submit(&mut ring, n)?;
                } else {
                    in_flight -= 1;
                }
            }
        }
        drop(memory);
        Ok(clock.rate())
    }
}

/// Both directions of one stream and of 4, and 1 byte back and forth.
fn streams<S>(name: &str, connect: impl Fn() -> io::Result<S> + Sync) -> Result<()>
where
    S: Read + Write,
{
    let ask = |what: u8| -> Result<S> {
        let mut stream = connect().with_context(|| name.to_owned())?;
        stream.write_all(&[what])?;
        Ok(stream)
    };
    for n in [1, 4] {
        for (direction, what) in [("send", bench::DISCARD), ("receive", bench::SEND)] {
            let bytes = each(n, |_| {
                let mut stream = ask(what)?;
                let mut data = vec![0; bench::CHUNK];
                let mut clock = Clock::start();
                loop {
                    let n = if what == bench::DISCARD {
                        stream.write(&data)?
                    } else {
                        stream.read(&mut data)?
                    };
                    ensure!(n > 0, "the host closed the stream");
                    if !clock.count(n as u64) {
                        return Ok(clock.rate());
                    }
                }
            })?;
            let gigabits = bytes * 8.0 / 1e9;
            ok(format_args!(
                "{name}-{direction}-{n} = {gigabits:.1} Gbit/s"
            ));
        }
    }
    let mut stream = ask(bench::ECHO)?;
    let mut clock = Clock::start();
    let mut byte = [0];
    loop {
        stream.write_all(&byte)?;
        stream.read_exact(&mut byte)?;
        if !clock.count(1) {
            break;
        }
    }
    ok(format_args!(
        "{name}-echo = {:.0} round trips/s",
        clock.rate()
    ));
    Ok(())
}

/// The sum of what `n` threads of `job` give.
fn each(n: u32, job: impl Fn(u32) -> Result<f64> + Sync) -> Result<f64> {
    thread::scope(|s| {
        let threads: Vec<_> = (0..n)
            .map(|i| {
                s.spawn({
                    let job = &job;
                    move || job(i)
                })
            })
            .collect();
        (threads.into_iter())
            .map(|t| t.join().expect("no job panics"))
            .sum()
    })
}

/// Counts what is done in `TIME` after `WARM_UP`.
#[derive(Debug)]
struct Clock {
    from: Instant,
    to: Instant,
    done: u64,
}

impl Clock {
    fn start() -> Self {
        let from = Instant::now() + WARM_UP;
        Self {
            from,
            to: from,
            done: 0,
        }
    }

    /// Counts `n` more; false once the time is over.
    fn count(&mut self, n: u64) -> bool {
        let now = Instant::now();
        if now >= self.from + TIME {
            return false;
        }
        if now >= self.from {
            self.done += n;
            self.to = now;
        }
        true
    }

    /// A second.
    #[expect(clippy::cast_precision_loss, reason = "a rate is not that precise")]
    fn rate(&self) -> f64 {
        self.done as f64 / (self.to - self.from).as_secs_f64()
    }
}
