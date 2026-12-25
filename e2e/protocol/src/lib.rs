//! What an end-to-end test's guest tells the host running it, a line at a
//! time on its console: each check that passed, the failure that ended the
//! test, each step where it waits for the host to act, and the test's exit
//! status.

use std::fmt;

const PREFIX: &str = "e2e: ";

/// A line of the protocol, as `T` describes it.
#[derive(Debug, PartialEq, Eq)]
pub enum Line<T> {
    Ok(T),
    Fail(T),
    Step(T),
    Exit(T),
}

impl<'a> Line<&'a str> {
    /// The protocol line `line` is, if any.
    pub fn parse(line: &'a str) -> Option<Self> {
        let rest = line.trim_end().strip_prefix(PREFIX)?;
        match rest.split_once(' ')? {
            ("ok", what) => Some(Self::Ok(what.trim_start())),
            ("FAIL:", why) => Some(Self::Fail(why)),
            ("step", name) => Some(Self::Step(name)),
            ("exit", status) => Some(Self::Exit(status)),
            _ => None,
        }
    }
}

impl<T: fmt::Display> fmt::Display for Line<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ok(what) => write!(f, "{PREFIX}ok   {what}"),
            Self::Fail(why) => write!(f, "{PREFIX}FAIL: {why}"),
            Self::Step(name) => write!(f, "{PREFIX}step {name}"),
            Self::Exit(status) => write!(f, "{PREFIX}exit {status}"),
        }
    }
}

/// The steps, by the test that asks for them.
pub mod step {
    /// `fabric`, in order.
    ///
    /// The host injects a Receiver Error into rp0 and a Bad TLP into
    /// sw0.0, plugs a chip into sw0.1, unplugs it, plugs into rp1 a switch
    /// with a chip in sw1.0, plugs a chip into sw1.1, kills that chip's
    /// server, and unplugs rp1.
    pub const INJECT_ERRORS: &str = "inject-errors";
    pub const PLUG_SW0_1: &str = "plug-sw0.1";
    pub const UNPLUG_SW0_1: &str = "unplug-sw0.1";
    pub const PLUG_RP1: &str = "plug-rp1";
    pub const PLUG_SW1_1: &str = "plug-sw1.1";
    pub const KILL_SW1_1: &str = "kill-sw1.1";
    pub const UNPLUG_RP1: &str = "unplug-rp1";

    /// `chip`: the guest on a link but link 0 is ready for link 0's.
    ///
    /// The host then boots link 0's. Once it is done, the host writes
    /// `DONE` on the console of each other link's guest, which finishes its
    /// checks.
    pub const READY: &str = "ready";
    pub const DONE: &str = "done";

    /// `virtio`: the host counts the tap queues virtio-net attached, while the
    /// guest holds them.
    pub const PAIRS: &str = "pairs";

    /// `power`: the host presses the power button.
    pub const POWER: &str = "power";

    /// `nested`: the host reads the metrics.
    pub const NESTED: &str = "nested";

    /// `stop`: the host sends SIGTERM to the VMM.
    pub const STOP: &str = "stop";

    /// `virtio`: the host connects to the guest's `vsock::LISTEN` and has
    /// `vsock::LEN` bytes echoed.
    pub const VSOCK: &str = "vsock";
}

/// The `virtio` test's vsock ports and data.
pub mod vsock {
    pub const CID: u32 = 3;
    /// Where the host echoes what the guest sends.
    pub const ECHO: u32 = 1234;
    /// Where the guest echoes what the host sends.
    pub const LISTEN: u32 = 1235;
    pub const LEN: usize = 1 << 20;
}

/// `chip`, of one with an Ethernet port: the machine echoes what comes to
/// `ADDR` by UDP or TCP, on its bridge of taps (tools/tap-pair.sh),
/// throughout the test.
///
/// The bridge's network is 198.18.0.0/24, of those RFC 2544 sets aside for
/// tests: a cloud's DHCP may route addresses of 10.0.0.0/8 elsewhere.
pub mod echo {
    use std::net::{Ipv4Addr, SocketAddrV4};

    pub const ADDR: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(198, 18, 0, 1), 7007);
    /// The guest's own address.
    pub const GUEST: Ipv4Addr = Ipv4Addr::new(198, 18, 0, 2);
}

/// `bench`: what a guest asks of the host by the first byte of a stream, to
/// `PORT` by TCP or vsock.
pub mod bench {
    pub const PORT: u16 = 7008;
    /// The host reads until the guest closes the stream.
    pub const DISCARD: u8 = 0;
    /// The host writes until the guest closes the stream.
    pub const SEND: u8 = 1;
    /// The host echoes.
    pub const ECHO: u8 = 2;
    /// How much each side reads or writes at once.
    pub const CHUNK: usize = 128 << 10;
}

#[cfg(test)]
mod tests {
    use super::Line;

    #[test]
    fn lines_parse_as_they_print() {
        for line in [
            Line::Ok("sum = 3"),
            Line::Fail("no"),
            Line::Step("plug-rp1"),
            Line::Exit("0"),
        ] {
            assert_eq!(Line::parse(&line.to_string()), Some(line));
        }
        assert_eq!(Line::parse("[ 1.0] e2e: ok   x"), None);
    }
}
