//! What an end-to-end test's guest tells the host running it, a line at a
//! time on its console: each check that passed, and the failure that ended
//! the test.

use std::fmt;

const PREFIX: &str = "e2e: ";

/// A line of the protocol, as `T` describes it.
#[derive(Debug, PartialEq, Eq)]
pub enum Line<T> {
    Ok(T),
    Fail(T),
}

impl<'a> Line<&'a str> {
    /// The protocol line `line` is, if any.
    pub fn parse(line: &'a str) -> Option<Self> {
        let rest = line.trim_end().strip_prefix(PREFIX)?;
        match rest.split_once(' ')? {
            ("ok", what) => Some(Self::Ok(what.trim_start())),
            ("FAIL:", why) => Some(Self::Fail(why)),
            _ => None,
        }
    }
}

impl<T: fmt::Display> fmt::Display for Line<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ok(what) => write!(f, "{PREFIX}ok   {what}"),
            Self::Fail(why) => write!(f, "{PREFIX}FAIL: {why}"),
        }
    }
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

#[cfg(test)]
mod tests {
    use super::Line;

    #[test]
    fn lines_parse_as_they_print() {
        for line in [Line::Ok("sum = 3"), Line::Fail("no")] {
            assert_eq!(Line::parse(&line.to_string()), Some(line));
        }
        assert_eq!(Line::parse("[ 1.0] e2e: ok   x"), None);
    }
}
